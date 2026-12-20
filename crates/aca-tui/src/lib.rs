//! aca's interface: one screen lists every session (registered ones, plain tmux ones), shows the highlighted one's live screen,
//! ⏎ goes into it.
//!
//! All data comes from aca-core (the registry, the state hooks write, the panes actually in tmux) and aca-records (conversation
//! records, usage and cost, quotas, the directory a session really works in), and operations on sessions call aca-core's
//! functions too; this crate only handles how to list, how to draw, what keys do, and a few small states of its own (pins,
//! notes, seen, workspaces; see state.rs).

mod accounts;
mod acts;
mod acctpage;
mod ansi;
mod basket;
mod bill;
mod book;
mod browser;
mod caps;
mod channels;
mod clicked;
mod clip;
mod config;
mod copies;
mod create;
mod data;
mod diff;
mod exitlog;
mod follow;
mod groups;
mod gwpage;
mod handoff;
mod help;
mod history;
mod hl;
pub mod host;
mod ime;
pub mod jump;
mod kit;
mod mcp;
mod modelpick;
mod modrow;
mod nav;
mod notes;
mod ops;
mod overlay;
mod park;
mod pins;
mod plugins;
mod plugtune;
pub mod print;
mod reads;
mod refer;
mod rehome;
pub use host::rex::keys as rexkeys;
pub use host::tern::cli as ternui;
mod setup;
mod sheet;
mod spaces;
mod state;
mod subagent;
mod term;
mod theme;
mod tickets;
mod tools;
mod trace;
mod trace_page;
mod trust;
mod ui;
mod undo;
mod view;

use std::io::{IsTerminal, Write};

use aca_core::i18n::Tr;
use aca_core::{t, tr};

/// This crate's unit tests keep to a throwaway directory: the interface reads and writes the registry, the events log and
/// the settings in many places, and a test run must not touch the real ones. Called wherever a test can first get to them
#[cfg(test)]
pub(crate) fn test_home() {
    aca_core::paths::keep_in(std::env::temp_dir().join("aca-tui-unit-tests"));
}

/// Details of every key in the interface (`aca help keys`). The interface's `?` lists each page's keys itself (sheet.rs, acts.rs).
/// Long-form docs have one copy per language: when you change keys.txt, change keys.en.txt too
pub const KEYS: Tr = Tr::new(include_str!("keys.txt"), include_str!("keys.en.txt"));

/// `aca group rename`: the same code as `r` on a group in the interface (the places the interface remembers group names
/// change along with it)
pub use groups::rename_all as rename_group;
/// `aca note`: a group's note an interface kept in its own file is in the registry before the notes are read
pub use book::adopt_file as adopt_group_notes;
pub use config::new_group_dir;
pub use groups::scratch as scratch_group;
pub use groups::within as group_within;

/// Take out `--flag value` (both are removed from args so the value isn't taken as a keyword)
fn take_opt(args: &mut Vec<String>, flag: &str) -> Option<String> {
    let i = args.iter().position(|a| a == flag)?;
    args.remove(i);
    (i < args.len()).then(|| args.remove(i))
}

/// Builds the list view used without the interface (`-l` / straight in by keyword): with pins, notes,
/// seen marks and workspaces, on the last workspace. When `readonly` is true, all UI state stores are detached.
fn loaded(kw: &str, readonly: bool) -> anyhow::Result<ui::App> {
    let store = aca_core::store::Store::open_scoped().map_err(anyhow::Error::msg)?;
    let restricted = readonly || !store.is_owner();
    let sessions = data::collect_for(&store, !restricted, !restricted);
    let mut pins = pins::Pins::open(pins::Pins::default_path());
    let mut notes = notes::Notes::open(notes::Notes::default_path());
    notes.retain_visible(&store).map_err(anyhow::Error::msg)?;
    let mut reads = reads::Reads::open(reads::Reads::default_path());
    let mut spaces = spaces::Spaces::open(spaces::Spaces::default_path());
    if restricted {
        pins = pins.detached();
        notes = notes.detached();
        reads = reads.detached();
        spaces = spaces.detached();
    }
    let mut view = aca_records::paths::state_file("view").map(|p| state::View::load(&p)).unwrap_or_default();
    if !store.is_owner() {
        if let Some(g) = &view.group
            && !store.can_see_group(g).unwrap_or(false)
        {
            view.group = None;
        }
        if let Some(sel) = &view.selected
            && !sessions.iter().any(|s| s.tmux == *sel || s.name == *sel)
        {
            view.selected = None;
        }
    }
    let app = ui::App::new(kw.to_string(), sessions)
        .with_pins(pins)
        .with_notes(notes)
        // A copy: printing writes nothing (a group's note still in the notes file shows, and stays there)
        .with_book(book::Book::copy_from(&store))
        .with_marks(reads, spaces)
        // The scratch group's sessions come first here as in the interface. Only found, never made: printing writes nothing
        .with_group_hints(data::group_hints)
        .with_scratch(config::scratch_dir, |_| Err(String::new()));
    // Plain output and filtered lists share the workspace and ordering, without restoring the cursor or scope.
    if !readonly || !kw.is_empty() {
        view = state::View { space: view.space, session_order: view.session_order, ..Default::default() };
    }
    Ok(app.restore(view))
}

fn print_list(kw: &str) -> anyhow::Result<()> {
    let app = loaded(kw, false)?;
    let (rows, hidden) = app.visible();
    let width = ratatui::crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .ok()
        .or_else(|| std::env::var("COLUMNS").ok()?.parse().ok())
        .unwrap_or(50);
    let color = std::io::stdout().is_terminal();
    let mut lines: Vec<String> = ui::list_rows(&rows, app.sectioned(), width, None, app.who_width(), false)
        .into_iter()
        .flat_map(|r| r.lines)
        .map(|segs| segs.iter().map(|(t, st)| if color { ansi(t, *st) } else { t.clone() }).collect())
        .collect();
    if rows.is_empty() {
        lines.push(if kw.is_empty() {
            t!("tmux 中没有会话", "no sessions in tmux").to_string()
        } else {
            tr!("没有匹配「{kw}」的会话", "nothing matches “{kw}”")
        });
    }
    // The list here is always the default scope (open ones), so whatever it leaves out has stopped
    if hidden > 0 {
        lines.push(tr!("另有 {hidden} 个已停止", "{hidden} more, stopped"));
    }
    // Piped into head or the like that closes the pipe early: exit quietly, don't panic
    let mut out = std::io::stdout().lock();
    for l in lines {
        if writeln!(out, "{l}").is_err() {
            return Ok(());
        }
    }
    Ok(())
}

/// aca cost: print the billing panel's content (including the parts the panel only shows after m)
fn print_cost(range: Option<&str>, only: &[String]) {
    let sel = match range {
        Some("1" | "today") => 0,
        Some("30") => 2,
        Some("all") => 3,
        _ => 1,
    };
    let r = aca_records::usage::build_cached(only, theme::pal().series.len(), modrow::mod_note);
    let width = ratatui::crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .ok()
        .or_else(|| std::env::var("COLUMNS").ok()?.parse().ok())
        .unwrap_or(80);
    let color = std::io::stdout().is_terminal();
    let mut out = std::io::stdout().lock();
    // First say which accounts alone were counted (so a name that matched nothing shows too)
    if !only.is_empty() {
        let names: Vec<&str> =
            r.accounts.iter().filter(|a| r.ranges[3].by_src.iter().any(|b| b.name == a.name)).map(|a| a.name.as_str()).collect();
        let head = if names.is_empty() {
            tr!(
                " 找不到账号 {}(现有:{})",
                " no account named {} (there are: {})",
                only.join(" / "),
                r.accounts.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(" / ")
            )
        } else {
            tr!(" 仅显示 {}", " only {}", names.join(" + "))
        };
        let _ = writeln!(out, "{head}\n");
    }
    for l in bill::lines(&r, sel, true, width) {
        let s: String = l.spans.iter().map(|sp| if color { ansi(&sp.content, sp.style) } else { sp.content.to_string() }).collect();
        if writeln!(out, "{}", s.trim_end()).is_err() {
            return;
        }
    }
}

/// The terminal's own 16 colors → foreground code
fn named(c: ratatui::style::Color) -> Option<&'static str> {
    use ratatui::style::Color::*;
    Some(match c {
        Black => "30",
        Red => "31",
        Green => "32",
        Yellow => "33",
        Blue => "34",
        Magenta => "35",
        Cyan => "36",
        Gray => "37",
        DarkGray => "90",
        LightRed => "91",
        LightGreen => "92",
        LightYellow => "93",
        LightBlue => "94",
        LightMagenta => "95",
        LightCyan => "96",
        White => "97",
        _ => return None,
    })
}

fn ansi(t: &str, st: ratatui::style::Style) -> String {
    use ratatui::style::{Color, Modifier};
    let mut codes = vec![];
    if st.add_modifier.contains(Modifier::BOLD) {
        codes.push("1");
    }
    if st.add_modifier.contains(Modifier::DIM) {
        codes.push("2");
    }
    let fg;
    match st.fg {
        Some(Color::Indexed(n)) => {
            fg = format!("38;5;{n}");
            codes.push(&fg);
        }
        // State colors (theme.rs)
        Some(Color::Rgb(r, g, b)) => {
            fg = format!("38;2;{r};{g};{b}");
            codes.push(&fg);
        }
        // The terminal's own 16 colors (color names written in the theme file)
        Some(c) => codes.extend(named(c)),
        None => {}
    }
    // Billing's split bars: within one cell the first segment is the foreground, the second the background
    let bg;
    match st.bg {
        Some(Color::Indexed(n)) => {
            bg = format!("48;5;{n}");
            codes.push(&bg);
        }
        Some(Color::Rgb(r, g, b)) => {
            bg = format!("48;2;{r};{g};{b}");
            codes.push(&bg);
        }
        _ => {}
    }
    if codes.is_empty() { t.to_string() } else { format!("\x1b[{}m{t}\x1b[0m", codes.join(";")) }
}

/// Which accounts alone billing counts: `--only` can be given several times, or comma-separated
fn take_only(args: &mut Vec<String>) -> Vec<String> {
    let mut only: Vec<String> = vec![];
    while let Some(o) = take_opt(args, "--only") {
        only.extend(o.split(',').map(str::trim).filter(|x| !x.is_empty()).map(String::from));
    }
    only
}

/// The commands outside the interface that share its code: `aca cost | setup | account | theme | tmux | next …`. Anything
/// else = None
pub fn command(name: &str, args: &[String]) -> Option<i32> {
    if name == "next" && args.iter().any(|a| a == "--json") {
        return Some(jump::next_json(args));
    }
    if let Some(code) = host::command(name, args) {
        return Some(code);
    }
    Some(match name {
        // What to decide after installing: register accounts, whether to wire Claude's status bar (a table in the terminal)
        "setup" => setup::run(args),
        "account" => setup::account(args),
        "theme" => theme::run(args, std::io::stdout().is_terminal()),
        "cost" => {
            let mut args = args.to_vec();
            let only = take_only(&mut args);
            print_cost(args.first().map(String::as_str), &only);
            0
        }
        _ => return None,
    })
}

fn ctl(args: &[String]) -> Result<(), String> {
    use host::control::{ControlClient, Message, Role, Status};

    // A navigation receipt alone can reveal whether a private session or group exists.
    let store = aca_core::store::Store::open_scoped()?;
    if !store.is_owner() {
        return Err(tr!("只有所有者可以控制常驻界面", "only the owner can control the resident TUI"));
    }
    let (args, json) = match args {
        [rest @ .., flag] if flag == "--json" => (rest, true),
        _ => (args, false),
    };
    let Some((cmd, rest)) = args.split_first() else {
        return Err(tr!("aca ui ctl 缺少子命令", "missing an aca ui ctl subcommand"));
    };
    let id = aca_core::paths::short_id();
    let target = |s: &str| !s.trim().is_empty() && !s.starts_with('-');
    let request = match (cmd.as_str(), rest) {
        ("refresh", []) => Message::Refresh { id },
        ("open-history", []) => Message::OpenHistory { id },
        ("select-session", [key]) if target(key) => {
            let session = store.find(key)?.map_or_else(|| key.clone(), |s| s.id);
            Message::SelectSession { id, session }
        }
        ("select-group", [group]) if target(group) => Message::SelectGroup { id, group: group.clone() },
        ("open-history", _) => return Err(tr!("open-history 不接受参数", "open-history takes no arguments")),
        ("refresh", _) => return Err(tr!("refresh 不接受参数", "refresh takes no arguments")),
        ("select-session", _) => return Err(tr!("select-session 需要一个会话 id", "select-session requires exactly one session id")),
        ("select-group", _) => return Err(tr!("select-group 需要一个分组名", "select-group requires exactly one group name")),
        _ => return Err(tr!("未知的 aca ui ctl 子命令 {cmd}", "unknown aca ui ctl subcommand {cmd}")),
    };
    let key = host::current()
        .control_endpoint()
        .ok_or_else(|| tr!("当前宿主不支持控制常驻界面", "this host doesn't support resident TUI control"))?;
    let mut client = ControlClient::connect(&key, Role::Ctl)
        .map_err(|e| tr!("无法连接当前窗口的常驻界面:{e}", "can't connect to this window's resident TUI: {e}"))?;
    let reply = client.send(&request).map_err(|e| tr!("常驻界面控制请求失败:{e}", "resident TUI request failed: {e}"))?;
    let status = match reply {
        Some(Status::Accepted) => "accepted",
        Some(Status::Applied) => "applied",
        Some(Status::Busy) => "busy",
        Some(Status::Missing) => "missing",
        None => return Err(tr!("常驻界面没有返回状态", "the resident TUI returned no status")),
    };
    if json {
        println!("{}", serde_json::json!({ "status": status, "pane": client.pane, "instance": client.instance }));
    } else {
        println!("{status}");
    }
    Ok(())
}

/// `aca ui …` (plain `aca` with no arguments too)
pub fn main(mut args: Vec<String>) -> anyhow::Result<()> {
    if let [flag, ids @ ..] = args.as_slice()
        && flag == "--refresh-history-cards"
    {
        ops::refresh_now(ids);
        return Ok(());
    }
    if let [cmd, rest @ ..] = args.as_slice()
        && cmd == "ctl"
    {
        return ctl(rest).map_err(anyhow::Error::msg);
    }
    if let Some(c) = take_opt(&mut args, "--client") {
        data::set_client(c);
    }
    // `--ref` (the `[keys] ref` hotkey): pop the list up to pick a session whose reference goes where you're typing; that list
    // is this interface again, opened with `--insert <pane>` (see refer.rs)
    if args.iter().any(|a| a == "--ref") {
        return refer::run(&mut args);
    }
    if let Some(p) = take_opt(&mut args, "--insert") {
        data::set_insert(p);
    }
    // When the popup takes only one side of the screen: wherever the highlight moves, this client switches there (see follow.rs)
    if args.iter().any(|a| a == "--follow") {
        follow::ask();
    }
    // Passed by the interface's own exec when ^L restarts it: where to open (list / bill: the time range); not for people
    let restarted = take_opt(&mut args, "--restarted");
    let only = take_only(&mut args);
    // m's list (fzf) runs this child process as a name is typed and on Tab: what would that name make (see ops.rs)
    if let Some(i) = args.iter().position(|a| a == "--typed-group") {
        let _ = write!(std::io::stdout(), "{}", ops::typed_says(args.get(i + 1).is_some_and(|a| a == "tab")));
        return Ok(());
    }
    // Older interfaces may still invoke this flag. Nothing expires.
    if args.iter().any(|a| a == "--purge") {
        return Ok(());
    }
    // $ in the interface starts this child process to do the reading (it takes a lot of memory, freed when done); the result
    // comes back as JSON
    if args.iter().any(|a| a == "--cost-json") {
        let _store = aca_core::store::Store::open_scoped().map_err(anyhow::Error::msg)?;
        // An older binary ignores the flag. Let clients distinguish that response without guessing from model names.
        #[derive(serde::Serialize)]
        struct Billing {
            #[serde(flatten)]
            report: aca_records::usage::Report,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            include_unpriced: bool,
        }
        let include_unpriced = args.iter().any(|a| a == "--include-unpriced");
        let report = aca_records::usage::build_cached_with_usage(&only, theme::pal().series.len(), modrow::mod_note, include_unpriced);
        let _ = serde_json::to_writer(std::io::stdout().lock(), &Billing { report, include_unpriced });
        return Ok(());
    }
    if let Some(i) = args.iter().position(|a| a == "--snapshot") {
        let (w, h) =
            args.get(i + 1).and_then(|s| s.split_once('x')).and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))).unwrap_or((46, 30));
        let _ = write!(std::io::stdout(), "{}", ui::snapshot(w, h, args.get(i + 2).map(String::as_str).unwrap_or(""))?);
        return Ok(());
    }
    let dry = args.iter().any(|a| a == "-n");
    let list_only = args.iter().any(|a| a == "-l");
    let json_out = args.iter().any(|a| a == "--json");
    let kw = args.iter().filter(|a| !a.starts_with('-')).cloned().collect::<Vec<_>>().join(" ");
    let tty = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    if tty && !dry && !list_only {
        let _ = std::thread::Builder::new().spawn(aca_core::session::maybe_gc);
    }

    if let Some(id) = args.iter().find_map(|a| if a == "--accounts" { Some("") } else { a.strip_prefix("--accounts=") }) {
        if !kw.is_empty() || dry || list_only || json_out {
            anyhow::bail!(
                "{}",
                tr!("--accounts 不能和关键词、-l、--json 或 -n 一起用", "--accounts cannot be combined with a keyword, -l, --json or -n")
            );
        }
        if !tty {
            anyhow::bail!("{}", tr!("账号管理需要交互式终端", "account management requires an interactive terminal"));
        }
        return ui::run(String::new(), None, Some(id));
    }
    if json_out && dry {
        anyhow::bail!("{}", tr!("--json 不能和 -n 一起用", "--json cannot be combined with -n"));
    }
    if json_out && !list_only && tty {
        anyhow::bail!("{}", tr!("--json 需要和 -l 一起用", "--json requires -l"));
    }
    if list_only || (!tty && !dry) {
        if json_out {
            let list = loaded(&kw, true)?.list_snapshot();
            let json = serde_json::to_string(&list)?;
            if let Err(e) = writeln!(std::io::stdout().lock(), "{json}")
                && e.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(e.into());
            }
        } else {
            print_list(&kw)?;
        }
        return Ok(());
    }
    let mut filter = kw.clone();
    if !kw.is_empty() {
        // Only look in the workspace you were last on (other workspaces, h especially, are neither entered directly nor printed)
        let app = loaded("", false)?;
        let hits = app.matching(&kw);
        if dry {
            match hits.as_slice() {
                [one] => println!("{}\t{}", one.name, one.title),
                [] => println!("{}", tr!("没有匹配「{kw}」的会话", "no session matches “{kw}”")),
                many => many.iter().for_each(|s| println!("{}\t{}", s.name, s.title)),
            }
            return Ok(());
        }
        if let [one] = hits.as_slice() {
            match host::navigation::direct(host::current(), one) {
                host::DirectOpen::Handled => return Ok(()),
                host::DirectOpen::Returned => filter.clear(), // back from detach, show the full list
                host::DirectOpen::Fallback => {}
            }
        }
    }
    ui::run(filter, restarted, None)
}

// Commands that do what the interface does, for front ends without it (Rex's actions): `aca ref`, `aca handoff`

/// `aca ref <id>`: the two lines `c` → `b` pastes in the interface: who the session is, how to look at it and send it word.
/// None = not a registered session with an agent
pub fn reference_of(id: &str) -> Option<String> {
    let store = aca_core::store::Store::open_scoped().ok()?;
    data::collect_for(&store, false, false).iter().find(|s| s.deck_id == id).and_then(data::reference)
}

/// What `aca handoff` did
#[derive(Debug, PartialEq)]
pub struct HandedOff {
    /// The new session
    pub id: String,
    /// The handoff note went in; false = it waits in the new session's note (`s` in the interface sends it)
    pub sent: bool,
    pub msg: String,
}

/// `aca handoff <id> --to <tool:account> [--also …]`: what `H` does in the interface. The new session opens in the original's
/// directory and group (under Rex: in that group's Rex session), and gets the handoff note once it's ready (at most a
/// minute); `also` goes at its end as "另外交代" (also), after the note the interface keeps for the original, which it uses
/// up as `H` does. Not sent in time: the note is left as the new session's note, and so said
pub fn handoff(id: &str, to: &str, also: &str, within: Option<std::time::Duration>) -> Result<HandedOff, String> {
    use aca_records::agent::Agent;
    let by = within.map(|w| std::time::Instant::now() + w);
    let store = aca_core::store::Store::open_scoped()?;
    let s = data::collect_for(&store, false, false).into_iter().find(|s| s.deck_id == id).ok_or_else(|| tr!("没有会话 {id}", "no session {id}"))?;
    if !matches!(s.agent, Agent::Claude | Agent::Codex) {
        return Err(t!("只能交接 Claude / Codex 会话", "only Claude / Codex sessions can be handed off").into());
    }
    let cfg = aca_core::config::load();
    let pick = aca_core::agent::pick(&cfg, to)?;
    let mut from = handoff::source(&s)?;
    let key = notes::key(&s);
    let mut kept = notes::Notes::open(notes::Notes::default_path());
    let had = kept.get(&key).map(str::to_string);
    let said: Vec<&str> = [had.as_deref(), Some(also)].into_iter().flatten().map(str::trim).filter(|n| !n.is_empty()).collect();
    from.note = (!said.is_empty()).then(|| said.join("\n\n"));
    let mut d = create::Draft::from(Some(&s), data::group_hints);
    let agent = tools::load().into_iter().find(|t| t.tool == pick.tool && (t.account == pick.account || t.account.is_empty())).map(|t| t.agent);
    (d.tool, d.account) = (pick.tool.clone(), pick.account.clone());
    let req = d.finish()?;
    let done = |kept: &mut notes::Notes| {
        if had.is_some() {
            let _ = kept.set(&key, "");
        }
    };
    match handoff::run_within(&from, &req, agent.unwrap_or(Agent::None), by) {
        ops::Outcome::Made { msg, id } => {
            done(&mut kept);
            Ok(HandedOff { id, sent: true, msg })
        }
        ops::Outcome::Handed { msg, id, note } => {
            done(&mut kept);
            kept.set(&id, &note).map_err(|e| e.to_string())?;
            Ok(HandedOff { id, sent: false, msg })
        }
        ops::Outcome::Failed(m) => Err(m),
        _ => Err(t!("交接失败", "not handed off").into()),
    }
}

/// `aca names --json`: the `n` menu ([`tools::load`]: this Mac's rows, then the special environments') as [`tools::rows`]
/// writes it. Each account's login is asked side by side, as the menu does; quotas are the ones recorded here, as the menu
/// reads them
pub fn names_json() -> String {
    use aca_records::agent::Agent;
    use std::collections::HashMap;
    let menu = tools::load();
    let logins: HashMap<String, accounts::Login> = std::thread::scope(|sc| {
        let asks: Vec<_> = menu
            .iter()
            .filter(|t| t.has_login() && t.problem.is_none())
            .map(|t| (tools::spec(&t.tool, &t.account), sc.spawn(move || accounts::login(t.agent, &t.account))))
            .collect();
        asks.into_iter().filter_map(|(k, h)| Some((k, h.join().ok()?))).collect()
    });
    let quotas: Vec<_> = [Agent::Claude, Agent::Codex, Agent::Agy].into_iter().flat_map(rehome::quotas).collect();
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let off = aca_records::usage::local_offset();
    let quota = |t: &tools::Tool| {
        let q = rehome::quota_of(&quotas, t.agent, if t.account.is_empty() { &t.name } else { &t.account });
        let text: String = q.map(|q| rehome::quota_spans(Some(&q), at, off).iter().map(|s| s.content.as_ref()).collect()).unwrap_or_default();
        // The menu pads it into columns: one gap between parts is enough here
        text.split("  ").map(str::trim).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("  ")
    };
    let rows = tools::rows(&menu, &|t| logins.get(&tools::spec(&t.tool, &t.account)).cloned(), &quota);
    serde_json::to_string(&rows).unwrap_or_else(|_| "[]".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_colors_keep_the_background_of_split_cells() {
        use ratatui::style::{Color, Style};
        let st = Style::new().fg(Color::Rgb(1, 2, 3)).bg(Color::Rgb(4, 5, 6));
        assert_eq!(ansi("▌", st), "\x1b[38;2;1;2;3;48;2;4;5;6m▌\x1b[0m");
        assert_eq!(ansi("x", Style::new()), "x");
        // Color names written in a theme (blue, darkgray) carry over too
        assert_eq!(ansi("x", Style::new().fg(Color::Blue)), "\x1b[34mx\x1b[0m");
        assert_eq!(ansi("x", Style::new().fg(Color::DarkGray)), "\x1b[90mx\x1b[0m");
        assert_eq!(ansi("x", Style::new().fg(Color::Reset)), "x");
    }

    #[test]
    fn client_is_taken_out_before_the_keyword() {
        let mut a: Vec<String> = ["--client", "/dev/ttys003", "foo"].map(String::from).to_vec();
        assert_eq!(take_opt(&mut a, "--client").as_deref(), Some("/dev/ttys003"));
        assert_eq!(a, ["foo"]);
        let mut a: Vec<String> = ["foo", "--client"].map(String::from).to_vec();
        assert_eq!(take_opt(&mut a, "--client"), None); // no value given
        assert_eq!(a, ["foo"]);
        assert_eq!(take_opt(&mut a, "--client"), None);
    }

    fn mk_session(id: &str, title: &str, group: &str, state: data::State, slot: (usize, i64, i64)) -> data::Session {
        data::Session {
            name: id.into(),
            tmux: format!("${id}"),
            title: title.into(),
            group: group.into(),
            state,
            active_at: 100,
            deck_id: id.into(),
            pane: format!("%{id}"),
            slot,
            blank: false,
            ..data::blank_row(group, 0)
        }
    }

    #[test]
    fn list_snapshot_follows_app_pins_reads_workspace_and_filter() {
        let sessions = || {
            vec![
                // `b` sorts ahead of `a` before pins are applied; pinning `a` must move both order and initial selection.
                mk_session("b", "AlphaDesk", "work", data::State::Unread, (0, 0, 10)),
                mk_session("a", "ZuluDesk", "work", data::State::Idle, (0, 1, 20)),
                mk_session("c", "BetaDesk", "ops", data::State::Idle, (1, 0, 30)),
                mk_session("d", "OtherSpace", "other", data::State::Running, (2, 0, 40)),
                mk_session("e", "StoppedOne", "work", data::State::Stopped, (0, 2, 50)),
                data::blank_row("empty", 3),
            ]
        };
        let make_app = |kw: &str, space: char| {
            let mut pins = pins::Pins::open(None);
            pins.toggle("a").unwrap();
            let mut reads = reads::Reads::open(None);
            reads.mark_unread("c", &|_| true).unwrap();
            let mut spaces = spaces::Spaces::open(None);
            spaces.set("d", Some('2'));
            ui::App::new(kw.to_string(), sessions()).with_pins(pins).with_marks(reads, spaces).restore(state::View { space, ..Default::default() })
        };

        // Workspace 1 (default Scope::Open): pinned `a`, open `b` and `c` (marked unread), excludes space 2 (`d`),
        // hides unpinned stopped `e`, skips empty-group placeholder `empty`, and skips group headers for jump hints.
        let home = make_app("", spaces::HOME).list_snapshot();
        assert_eq!(home.selected.as_deref(), Some("a"));
        assert_eq!(
            home.rows,
            vec![
                nav::ListRow {
                    id: "a".into(),
                    title: "ZuluDesk".into(),
                    key: "d".into(),
                    pin: true,
                    state: "idle",
                    host: "local".into(),
                    backend: "stopped",
                },
                nav::ListRow {
                    id: "b".into(),
                    title: "AlphaDesk".into(),
                    key: "f".into(),
                    pin: false,
                    state: "unread",
                    host: "local".into(),
                    backend: "stopped",
                },
                nav::ListRow {
                    id: "c".into(),
                    title: "BetaDesk".into(),
                    key: "s".into(),
                    pin: false,
                    state: "unread",
                    host: "local".into(),
                    backend: "stopped",
                },
            ]
        );

        // Filtered in workspace 1: single match uses jump_hints(1) == ["s"].
        let filtered = make_app("alpha", spaces::HOME).list_snapshot();
        assert_eq!(filtered.selected.as_deref(), Some("b"));
        assert_eq!(
            filtered.rows,
            vec![nav::ListRow {
                id: "b".into(),
                title: "AlphaDesk".into(),
                key: "s".into(),
                pin: false,
                state: "unread",
                host: "local".into(),
                backend: "stopped",
            }]
        );

        // Filtering ignores Scope::Open, so a stopped session in this workspace appears as state "stopped".
        let stopped = make_app("stopped", spaces::HOME).list_snapshot();
        assert_eq!(stopped.selected.as_deref(), Some("e"));
        assert_eq!(
            stopped.rows,
            vec![nav::ListRow {
                id: "e".into(),
                title: "StoppedOne".into(),
                key: "s".into(),
                pin: false,
                state: "stopped",
                host: "local".into(),
                backend: "stopped",
            }]
        );

        // Workspace 2 only includes sessions assigned to workspace 2.
        let ws2 = make_app("", '2').list_snapshot();
        assert_eq!(ws2.selected.as_deref(), Some("d"));
        assert_eq!(
            ws2.rows,
            vec![nav::ListRow {
                id: "d".into(),
                title: "OtherSpace".into(),
                key: "s".into(),
                pin: false,
                state: "running",
                host: "local".into(),
                backend: "stopped",
            }]
        );

        // Unmatched filter returns null selected and empty rows.
        let none = make_app("nomatch", spaces::HOME).list_snapshot();
        assert_eq!(none, nav::ListSnapshot { selected: None, rows: vec![] });
        assert_eq!(serde_json::to_value(&none).unwrap(), serde_json::json!({ "selected": null, "rows": [] }));
    }
}
