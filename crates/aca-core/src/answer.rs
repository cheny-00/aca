//! Pressing keys for another session: `aca answer` (answering a confirmation prompt) and `aca interrupt` (stopping the
//! turn it's running, see [`interrupt`]).
//!
//! `aca answer`: answers for a session waiting for a confirmation. Plain messages and `aca send` never type into a
//! confirmation prompt (Enter might pick the default option right away), so answering only goes through here: first check
//! it's still asking the same question and what kind of prompt it is, then press the keys, then record an `ask.answered`.
//!
//! - Multiple choice (AskUserQuestion): press the option's number, which selects it at once (tested on 2.1.294, with one
//!   question at a time). With several questions at once or multi-select, it isn't answered for you
//! - Permission prompts: the number and order of options vary, so only approve and deny, with the two keys each tool
//!   defines ([`Agent::permission_keys`]). Claude sends no hook after Esc denies (not even Stop): this marks it idle itself
//! - `esc` ([`DISMISS`]): closes a choice question (one or several) without picking, where the tool is known to stop and
//!   wait for you after that ([`Agent::dismiss_key`], Claude's Esc); a permission prompt is denied. Marked idle as a deny is
//! - Startup gates recognized only from the screen (trust this folder, an update is available, hooks need review): only
//!   recognized when the screen has a run of numbered options ([`gate`]); move to the option with the arrow keys, then
//!   press Enter (pressing a number doesn't always select in these); capture the screen once more before pressing, and
//!   only press if it's still the same prompt
//! - Anything else whose kind can't be told isn't pressed for you
//!
//! Who may press: from outside, you can press anything; an agent (calling from inside a session) may only press for the
//! sessions it delegated (whose parent is it, or further down). A person pressing in an interface ([`answer_for_you`]) isn't
//! an agent, wherever the interface was opened: it's recorded as you.

use std::hash::{DefaultHasher, Hash, Hasher};

use serde_json::json;

use crate::agent::{self, Agent};
use crate::backend::{self, Key, Pane};
use crate::config::Config;
use crate::i18n::Tr;
use crate::paths::{self, Res};
use crate::runtime::{self, Run};
use crate::screen::{Gate, Seen, gate, gate_keys};
use crate::status::{self, State};
use crate::store::{Session, Store};
use crate::{event, session, t, tr};

/// What it's asking, as answering reads it: the hook's report (while it still waits on it), or a startup gate read off the
/// screen when the hook reported no kind. What an interface shows, and what [`answer_for_you`] compares with before pressing
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Asking {
    /// The question (a gate: the lines above its options)
    pub ask: String,
    /// choice / permission / gate; empty = can't tell (or the hook's report is no longer a live wait)
    pub kind: String,
    /// A choice's options (only the first question's), a gate's options
    pub opts: Vec<String>,
    /// Several questions at once, or multi-select: one number can't answer it
    pub multi: bool,
    /// A gate: what was recognized on the screen (pressing walks from its highlight)
    pub gate: Option<Gate>,
    pub run_gen: u64,
    pub ask_seq: u64,
    /// Turn, backend and prompt generation. Filling in an agy command can change the hook time.
    pub stamp: u64,
    /// Visible text also covers options and highlights missing from hook reports.
    pub screen: u64,
    /// Bound at display time, before a picker or a queued job can outlive its pane.
    pub target: u64,
}

fn fingerprint(value: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

impl Asking {
    pub fn at(mut self, s: &Session, pane: &Pane) -> Self {
        let session = (&s.id, s.created, &s.tool, &s.account);
        let owner = (&pane.id, pane.agent, &pane.pane, pane.pid);
        self.target = fingerprint((session, owner));
        self
    }
}

fn agy_command(r: &Run, ask: &str) -> bool {
    if ask.is_empty() || r.agy.as_ref().is_some_and(|a| a.tool_confirmation_pending == Some(false)) {
        return false;
    }
    // The title can advance while the previous command is still on screen.
    if r.ask.is_empty() {
        return r.agy_previous_command != fingerprint(ask);
    }
    r.agy_previous_command == 0 || r.agy_previous_command == fingerprint(ask)
}

/// Use the current screen for startup gates and for agy confirmations, whose title feed omits the command.
pub fn asking(r: &Run, screen: &[String]) -> Asking {
    let backend = r.backend.as_ref().map(|b| (&b.kind, &b.server, &b.pane));
    let generation = if r.agy.is_some() { r.agy_confirmation } else { r.ts };
    let mut a = Asking {
        run_gen: r.run_gen,
        ask_seq: r.ask_seq,
        stamp: fingerprint((backend, &r.status, &r.conv, r.turn, &r.prompt_id, r.agy.is_some(), generation)),
        screen: fingerprint(screen.iter().map(|l| l.trim_end()).filter(|l| !l.is_empty()).collect::<Vec<_>>()),
        ..Default::default()
    };
    // The title feed signals a confirmation but only the command dialog has verified keys.
    if r.agy.is_some() {
        if let Seen::Ask(ask) = agent::agy::Agy.screen(screen)
            && r.status == "waiting"
            && r.ask_kind == "permission"
            && agy_command(r, &ask)
        {
            a.ask = ask;
            a.kind = "permission".into();
        }
        return a;
    }
    if r.ask_kind.is_empty()
        && let Some(g) = gate(screen)
    {
        return Asking { ask: g.title.clone(), kind: "gate".into(), opts: g.opts.clone(), gate: Some(g), ..a };
    }
    let kind = if r.status == "waiting" { r.ask_kind.clone() } else { String::new() };
    Asking { ask: r.ask.clone(), kind, opts: r.ask_opts.clone(), multi: r.ask_multi, ..a }
}

/// The keys an interface can offer for it, by the same rules [`answer`] presses by
#[derive(Clone, Debug, PartialEq)]
pub enum Offer {
    /// An option's number, 1 to this
    Number(usize),
    /// Allow (this once) / deny
    YesNo,
    /// Only in its own screen
    Nothing,
}

/// A single choice or a gate: by number (options listed, at most 9); a permission prompt: yes / no where this tool's keys are
/// known (`agent` None = unknown tool); anything else is answered in its own screen
pub fn offer(agent: Option<&dyn Agent>, a: &Asking) -> Offer {
    let Some(agent) = agent.filter(|x| x.delivery() != agent::Delivery::Keep) else { return Offer::Nothing };
    match a.kind.as_str() {
        "choice" | "gate" if !a.multi && !a.opts.is_empty() => Offer::Number(a.opts.len().min(9)),
        "permission" if agent.permission_keys().is_some() => Offer::YesNo,
        _ => Offer::Nothing,
    }
}

/// Why [`answer_for_you`] didn't answer
#[derive(Debug, PartialEq)]
pub enum Unanswered {
    /// It isn't asking what was shown any more (another question, answered meanwhile, no longer waiting): nothing pressed
    Changed,
    Failed(String),
}

/// What it's asking (printed by `aca answer <session>` without an answer). `screen` = its current screen (only needed for
/// prompts recognized from the screen)
pub fn show(s: &Session, r: &Run, screen: &[String]) -> String {
    let asks = asking(r, screen);
    if let Some(g) = asks.gate {
        let mut out = tr!("{} 正在询问:{}", "{} is asking: {}", s.id, g.title);
        for (i, o) in g.opts.iter().enumerate() {
            out += &format!("\n  {} {o}", i + 1);
        }
        return out
            + &tr!(
                "\n回答:aca answer {} <选项号>(启动时的确认框,只能从屏幕识别)",
                "\nanswer: aca answer {} <NUMBER> (a startup gate, seen only on screen)",
                s.id
            );
    }
    let mut out = tr!(
        "{} 正在询问:{}",
        "{} is asking: {}",
        s.id,
        if asks.ask.is_empty() { t!("(未提供问题内容)", "(no question given)") } else { &asks.ask }
    );
    let kind = if r.agy.is_some() { &asks.kind } else { &r.ask_kind };
    match kind.as_str() {
        "choice" if r.ask_multi => {
            out += t!(
                "\n包含多个问题(或可多选),无法用一个数字回答:请在它的界面中回答",
                "\nseveral questions (or multiple choice): one number can't answer it; answer in its own screen"
            )
        }
        "choice" => {
            for (i, o) in r.ask_opts.iter().enumerate() {
                out += &format!("\n  {} {o}", i + 1);
            }
            out += &tr!("\n回答:aca answer {} <选项号>", "\nanswer: aca answer {} <NUMBER>", s.id);
        }
        "permission" => out += &tr!("\n回答:aca answer {} yes|no", "\nanswer: aca answer {} yes|no", s.id),
        _ => out += t!("\n无法识别确认框类型:请在它的界面中回答", "\ncan't tell what kind of prompt this is; answer in its own screen"),
    }
    out
}

/// Called from inside a session: it may only answer the ones it delegated (walk up the parents until reaching it)
fn may_answer(store: &Store, me: &str, target: &Session) -> bool {
    let mut up = target.parent.clone();
    for _ in 0..32 {
        if up == target.id || !runtime::safe_id(&up) {
            return false;
        }
        // Store::get also accepts titles and prefixes. Delegation links must be exact.
        let Ok(parent) = store.get(&up) else { return false };
        if parent.id != up || parent.archived != 0 || parent.history != 0 {
            return false;
        }
        if up == me {
            return true;
        }
        up = parent.parent;
    }
    false
}

/// The answer that closes the question instead of picking an option (Esc): a choice, one question or several, where the
/// tool is known to stop and wait for you after it ([`Agent::dismiss_key`]); a permission prompt is denied, as with `no`
pub const DISMISS: &str = "esc";

/// The keys to press and the line shown to the person
fn keys_for(agent: &dyn Agent, r: &Run, reply: &str) -> Res<(Key, String)> {
    if reply == DISMISS {
        return match r.ask_kind.as_str() {
            "choice" => agent.dismiss_key().map(|k| (k, DISMISS.to_string())).ok_or_else(|| {
                t!("尚不支持关掉该工具的提问:请在它的界面中回答", "this tool's questions can't be closed yet; answer in its own screen")
                    .to_string()
            }),
            "permission" => {
                let (_, no) = agent.permission_keys().ok_or(t!(
                    "尚不支持该工具的确认框:请在它的界面中回答",
                    "this tool's prompts can't be answered yet; answer in its own screen"
                ))?;
                Ok((no, DISMISS.to_string()))
            }
            _ => Err(t!(
                "无法识别询问类型,未代为回答:请在它的界面中回答",
                "can't tell what it's asking; nothing answered: answer in its own screen"
            )
            .into()),
        };
    }
    match r.ask_kind.as_str() {
        "choice" if r.ask_multi => Err(t!(
            "包含多个问题(或可多选),无法用一个数字回答:请在它的界面中回答",
            "several questions (or multiple choice): one number can't answer it; answer in its own screen"
        )
        .into()),
        "choice" => {
            let n: usize =
                reply.parse().map_err(|_| t!("选择题请输入选项号:1、2 …", "a choice takes an option number: 1, 2 …").to_string())?;
            let most = r.ask_opts.len().min(9);
            if n == 0 || n > most {
                return Err(tr!("只有 {most} 个选项", "there are only {most} options"));
            }
            const DIGITS: [char; 9] = ['1', '2', '3', '4', '5', '6', '7', '8', '9'];
            let label = format!("{n} {}", r.ask_opts[n - 1]);
            Ok((Key::Char(DIGITS[n - 1]), label))
        }
        "permission" => {
            let (yes, no) = agent.permission_keys().ok_or(t!(
                "尚不支持该工具的确认框:请在它的界面中回答",
                "this tool's prompts can't be answered yet; answer in its own screen"
            ))?;
            match reply {
                "yes" | "y" => Ok((yes, "yes".into())),
                "no" | "n" => Ok((no, "no".into())),
                _ => Err(t!("权限确认只能回答 yes 或 no", "a permission prompt takes only yes or no").into()),
            }
        }
        _ => Err(t!(
            "无法识别询问类型,未代为回答:请在它的界面中回答",
            "can't tell what it's asking; nothing answered: answer in its own screen"
        )
        .into()),
    }
}

/// Who is pressing: None from outside; from inside a session it's that session's id, and the target must be one it
/// delegated (`what` is the action: "answer for" / "interrupt")
fn caller(store: &Store, s: &Session, what: &str) -> Res<Option<String>> {
    let unknown = || t!("无法确认调用者身份", "can't verify the caller").to_string();
    let me = match std::env::var("ACA_SESSION_ID") {
        Ok(id) => (!id.is_empty()).then_some(id),
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => return Err(unknown()),
    };
    // A plugin's --session selects a row. Only agent invocations carry a delegated caller.
    match std::env::var("ACA_INVOKED_BY").as_deref() {
        Ok("agent") if me.is_some() => {}
        Ok("cli" | "service" | "timer" | "menu") if me.is_none() => {}
        Err(std::env::VarError::NotPresent) if std::env::var_os("ACA_PLUGIN_ID").is_none() => {}
        _ => return Err(unknown()),
    }
    if let Some(me) = &me {
        if *me == s.id {
            return Err(tr!("不能为自己{what}", "can't {what} yourself"));
        }
        if !may_answer(store, me, s) {
            return Err(tr!(
                "{} 不是你派出的会话:只能为自己派出的会话{what}",
                "{} isn't a session you dispatched: you can only {what} the ones you dispatched",
                s.id
            ));
        }
        let run = runtime::try_load(me)?;
        if !runtime::SourceGen::from_env_for(me).matches(run.run_gen) || !run.current_shift() {
            return Err(unknown());
        }
    } else if std::env::var_os("ACA_RUN_GEN").is_some() || std::env::var_os("ACA_ROUTER_SHIFT").is_some() {
        return Err(unknown());
    }
    Ok(me)
}

/// `aca interrupt`: stops the turn it's running (presses Esc), e.g. when it's heading the wrong way. Only pressed when it
/// really is running; not when it's waiting for a confirmation (in a confirmation prompt Esc means "deny"; to deny, use
/// `aca answer … no`). Afterwards it's idle: to have it carry on with different instructions, use `aca send` (typing in
/// starts a turn right away). After an interrupt, Codex doesn't start on queued messages by itself
pub fn interrupt(store: &Store, cfg: &Config, key: &str) -> Res<String> {
    let s = store.get(key)?;
    let me = caller(store, &s, t!("中止", "interrupt"))?;
    let (agent, _) = agent::of(cfg, &s)?;
    let keys = agent
        .interrupt_keys()
        .ok_or(t!("尚不支持中止该工具:请在它的界面中操作", "this tool can't be interrupted yet; do it in its own screen"))?;
    let (kind, pane) = session::locate_live(&s.id)?
        .filter(|(_, p)| p.agent && !p.dead && !p.pane.is_empty())
        .ok_or(t!("会话未运行", "the session isn't running"))?;
    match status::one_in(cfg, &s, backend::of(kind), Some(&pane), true).state {
        State::Running => {}
        State::Ask => {
            return Err(t!(
                "它正在等待确认,未在运行:如需拒绝,用 aca answer <会话> no",
                "it's waiting for a confirmation, not running: to refuse, aca answer <id> no"
            )
            .into());
        }
        _ => return Err(t!("它当前没有在运行的一轮,无需中止", "it has no running turn to interrupt").into()),
    }
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        backend::of(kind).keys(&pane.pane, &[*k])?;
    }
    if !agent.reports_interrupt() {
        // agy's idle redraw can beat this write. Only the first one to close the turn reports it.
        let (before, _) = runtime::update(&s.id, |r| {
            if r.agy.is_some() && !matches!(r.status.as_str(), "running" | "waiting") {
                return;
            }
            r.status = "idle".into();
            r.event = "Interrupt".into();
            r.clear_ask();
        });
        if before.agy.is_none() || matches!(before.status.as_str(), "running" | "waiting") {
            event::emit("turn.interrupted", &s.id, json!({ "by": me.unwrap_or_else(|| "you".into()) }));
        }
    }
    Ok(tr!("已中止 {} 正在运行的这一轮", "interrupted the running turn of {}", s.id))
}

/// Looked again before pressing, and the question isn't the same one any more
const CHANGED: Tr = Tr::new(
    "询问内容已变化,未回答:请重新查看 aca answer <会话>",
    "the question changed; nothing answered: look again with aca answer <id>",
);

/// Answers; returns the line shown to the person
pub fn answer(store: &Store, cfg: &Config, key: &str, reply: &str) -> Res<String> {
    answer_checked(store, cfg, key, reply, None)
}

/// Plugin requests cross a process boundary. Check both the caller and the prompt the picker displayed.
pub fn answer_checked(store: &Store, cfg: &Config, key: &str, reply: &str, shown: Option<&Asking>) -> Res<String> {
    let s = store.get(key)?;
    let me = caller(store, &s, t!("回答", "answer for"))?;
    match press(store, cfg, &s, reply, me, shown) {
        Ok(said) => Ok(tr!("已代 {} 回答:{said}", "answered for {}: {said}", s.id)),
        Err(Unanswered::Changed) => Err(CHANGED.get().into()),
        Err(Unanswered::Failed(e)) => Err(e),
    }
}

/// A person answering from an interface (the list's `s` on a row waiting for them): `saw` is what it showed them; nothing is
/// pressed unless that's still exactly what it asks. Not limited like an agent (only the sessions it dispatched), even when the
/// interface was opened inside a session and carries that session's ACA_SESSION_ID: `by` is you. Returns what was answered
/// (`2 B`, `yes`)
pub fn answer_for_you(store: &Store, cfg: &Config, key: &str, reply: &str, saw: &Asking) -> Result<String, Unanswered> {
    let s = store.get(key).map_err(Unanswered::Failed)?;
    press(store, cfg, &s, reply, None, Some(saw))
}

/// Still asking what was shown
fn still(saw: &Asking, now: &Asking) -> Result<(), Unanswered> {
    if saw == now { Ok(()) } else { Err(Unanswered::Changed) }
}

fn live_pane(id: &str) -> Result<(backend::Kind, Pane), Unanswered> {
    let found = session::locate_live(id).map_err(Unanswered::Failed)?;
    found
        .filter(|(_, p)| p.pid != 0 && p.agent && !p.dead && p.id == id && !p.pane.is_empty())
        .ok_or_else(|| Unanswered::Failed(t!("会话未运行", "the session isn't running").into()))
}

fn waiting(agent: &dyn Agent, pane: &Pane, r: &Run, screen: &[String]) -> bool {
    if screen.is_empty() || agent.delivery() == agent::Delivery::Keep || (agent.name() == "agy") != r.agy.is_some() {
        return false;
    }
    let seen = agent.screen(screen);
    if status::merge(Some(pane), r, Some(&seen), paths::now()).0 != State::Ask {
        return false;
    }
    if r.ask_kind.is_empty() { matches!(seen, Seen::Ask(_)) } else { r.status == "waiting" }
}

/// The agy title opens a blank question before the command reader fills it in.
fn same_wait(before: &Run, now: &Run) -> bool {
    before.run_gen == now.run_gen
        && before.backend == now.backend
        && before.conv == now.conv
        && before.turn == now.turn
        && before.prompt_id == now.prompt_id
        && before.status == now.status
        && before.ask_seq == now.ask_seq
        && before.ask_kind == now.ask_kind
        && before.ask_opts == now.ask_opts
        && before.ask_multi == now.ask_multi
        && before.agy.is_some() == now.agy.is_some()
        && if before.agy.is_some() {
            before.agy_confirmation == now.agy_confirmation && (before.ask.is_empty() || before.ask == now.ask)
        } else {
            before.ask == now.ask && before.ts == now.ts
        }
}

/// Keep the attempt even on a partial send. A lingering numbered box can look like a startup gate after clear_ask.
fn reserve(r: &mut Run, screen: &[String]) -> bool {
    let numbered = gate(screen).map(|g| fingerprint((r.run_gen, g.title, g.opts)));
    let id = if r.ask_seq != 0 || r.agy.is_some() {
        fingerprint((r.run_gen, r.ask_seq, r.agy_confirmation))
    } else if r.ask_kind.is_empty() {
        let Some(id) = numbered else { return false };
        id
    } else {
        fingerprint((r.run_gen, r.ts, &r.ask_kind, &r.ask, &r.ask_opts, r.ask_multi))
    };
    if r.answer_attempt.is_some_and(|(last, box_id)| last == id || (r.ask_kind.is_empty() && box_id == Some(id))) {
        return false;
    }
    r.answer_attempt = Some((id, numbered));
    true
}

fn press(store: &Store, cfg: &Config, s: &Session, reply: &str, me: Option<String>, saw: Option<&Asking>) -> Result<String, Unanswered> {
    let fail = |e: &str| Unanswered::Failed(e.into());
    let (agent, _) = agent::of(cfg, s).map_err(Unanswered::Failed)?;
    // Even a CLI request without a picker must not follow the previous caller to the next question.
    let r = runtime::try_load(&s.id).map_err(Unanswered::Failed)?;
    let (kind, pane) = live_pane(&s.id)?;
    let screen = backend::capture_in(kind, &pane.pane);
    if !waiting(&*agent, &pane, &r, &screen) {
        return Err(match saw {
            Some(_) => Unanswered::Changed,
            None => fail(t!("它当前未在等待确认", "it isn't waiting for a confirmation")),
        });
    }
    let asks = asking(&r, &screen).at(s, &pane);
    if let Some(saw) = saw {
        still(saw, &asks)?;
    }
    let reply = reply.trim();
    let (keys, said) = if let Some(g) = &asks.gate {
        answer_gate(g, reply)?
    } else {
        if r.agy.is_some() && asks.kind.is_empty() {
            return Err(fail(t!(
                "无法识别确认框类型:请在它的界面中回答",
                "can't tell what kind of prompt this is; answer in its own screen"
            )));
        }
        let (key, said) = keys_for(&*agent, &r, reply).map_err(Unanswered::Failed)?;
        (vec![key], said)
    };

    let _guard = crate::router::lock_shift(&s.id).map_err(Unanswered::Failed)?;
    let (verified_kind, verified) = live_pane(&s.id)?;
    let screen = backend::capture_in(verified_kind, &verified.pane);
    let current = store.get(&s.id).map_err(Unanswered::Failed)?;
    if current.id != s.id
        || current.archived != 0
        || current.history != 0
        || verified_kind != kind
        || verified.pane != pane.pane
        || verified.pid != pane.pid
    {
        return Err(Unanswered::Changed);
    }
    if me.is_some() && caller(store, &current, t!("回答", "answer for")).map_err(Unanswered::Failed)? != me {
        return Err(Unanswered::Changed);
    }
    let (_, _, claimed) = runtime::try_update_with(&s.id, |now| {
        Ok(same_wait(&r, now)
            && waiting(&*agent, &verified, now, &screen)
            && asking(now, &screen).at(&current, &verified) == asks
            && reserve(now, &screen))
    })
    .map_err(Unanswered::Failed)?;
    if !claimed {
        return Err(Unanswered::Changed);
    }
    backend::of(verified_kind).keys(&verified.pane, &keys).map_err(Unanswered::Failed)?;
    if asks.gate.is_none() {
        box_gone(verified_kind, &*agent, &verified.pane);
        // agy's next title update resumes or closes the turn. Claude may send no hook after a denial.
        if r.agy.is_none() {
            let refused = (r.ask_kind == "permission" && reply.starts_with('n')) || reply == DISMISS;
            runtime::try_update(&s.id, |now| {
                if same_wait(&r, now) {
                    now.status = if refused { "idle".into() } else { "running".into() };
                    now.clear_ask();
                }
            })
            .map_err(Unanswered::Failed)?;
        }
    }
    let by = me.unwrap_or_else(|| "you".into());
    event::emit("ask.answered", &s.id, json!({ "by": by, "answer": said, "ask": asks.ask, "kind": asks.kind }));
    Ok(said)
}

/// After pressing, wait for the prompt to leave the screen, at most 1.5 seconds: the list and `aca wait` go by the
/// screen, and until the prompt is redrawn away they still take it as asking (opencode redraws slowly, so `aca wait` right
/// after answering would read it as waiting for a confirmation again). Tools whose prompts can't be recognized on the
/// screen don't wait
fn box_gone(kind: backend::Kind, agent: &dyn Agent, pane: &str) {
    let t = std::time::Instant::now();
    while t.elapsed() < std::time::Duration::from_millis(1500)
        && matches!(agent.screen(&backend::capture_in(kind, pane)), crate::screen::Seen::Ask(_))
    {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn answer_gate(g: &Gate, reply: &str) -> Result<(Vec<Key>, String), Unanswered> {
    let n: usize = reply.parse().map_err(|_| {
        Unanswered::Failed(t!("这是启动时的确认框,请输入选项号:1、2 …", "this is a startup gate: give an option number: 1, 2 …").into())
    })?;
    if n == 0 || n > g.opts.len() {
        return Err(Unanswered::Failed(tr!("只有 {} 个选项", "there are only {} options", g.opts.len())));
    }
    Ok((gate_keys(g, n), format!("{n} {}", g.opts[n - 1])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_choice_or_a_known_permission_box_is_answered() {
        let claude = agent::builtin("claude").unwrap();
        let codex = agent::builtin("codex").unwrap();
        let q =
            Run { ask: "选 A 还是 B?".into(), ask_kind: "choice".into(), ask_opts: vec!["A".into(), "B".into()], ..Default::default() };
        assert_eq!(keys_for(claude, &q, "2").unwrap(), (Key::Char('2'), "2 B".to_string()));
        assert!(keys_for(claude, &q, "3").unwrap_err().contains("只有 2 个"));
        assert!(keys_for(claude, &q, "B").is_err() && keys_for(claude, &q, "0").is_err());
        assert!(keys_for(claude, &Run { ask_multi: true, ..q.clone() }, "1").unwrap_err().contains("界面中回答"));
        // Permission prompts: Claude approves with 1 and denies with Esc; Codex approves with y and denies with Esc (tested on 0.163)
        let p = Run { ask: "Bash:touch x".into(), ask_kind: "permission".into(), ..Default::default() };
        assert_eq!(keys_for(claude, &p, "yes").unwrap().0, Key::Char('1'));
        assert_eq!(keys_for(claude, &p, "no").unwrap().0, Key::Escape);
        assert!(keys_for(claude, &p, "2").is_err());
        assert_eq!((keys_for(codex, &p, "yes").unwrap().0, keys_for(codex, &p, "no").unwrap().0), (Key::Char('y'), Key::Escape));
        // Recognized only from the screen: not handled here (goes through gate)
        assert!(keys_for(claude, &Run { ask: "Hooks need review".into(), ..Default::default() }, "1").is_err());
    }

    #[test]
    fn esc_closes_a_question_where_the_tool_is_known_to_wait_after_it_and_denies_a_permission_prompt() {
        let claude = agent::builtin("claude").unwrap();
        let codex = agent::builtin("codex").unwrap();
        let q =
            Run { ask: "选 A 还是 B?".into(), ask_kind: "choice".into(), ask_opts: vec!["A".into(), "B".into()], ..Default::default() };
        // One question or several: Esc, recorded as esc
        assert_eq!(keys_for(claude, &q, DISMISS).unwrap(), (Key::Escape, DISMISS.to_string()));
        assert_eq!(keys_for(claude, &Run { ask_multi: true, ..q.clone() }, DISMISS).unwrap().0, Key::Escape);
        // A tool not known to stop and wait after it: not pressed
        assert!(keys_for(codex, &q, DISMISS).unwrap_err().contains("尚不支持关掉该工具的提问"));
        // A permission prompt: its deny key, as no
        let p = Run { ask: "Bash:touch x".into(), ask_kind: "permission".into(), ..Default::default() };
        assert_eq!(keys_for(claude, &p, DISMISS).unwrap().0, Key::Escape);
        assert_eq!(keys_for(codex, &p, DISMISS).unwrap().0, Key::Escape);
        // A kind it can't tell: nothing
        assert!(keys_for(claude, &Run { ask: "?".into(), ..Default::default() }, DISMISS).is_err());
    }

    #[test]
    fn what_it_says_back_follows_the_interface_language() {
        use crate::i18n::{self, Lang};
        let claude = agent::builtin("claude").unwrap();
        let p = Run { ask: "Bash:touch x".into(), ask_kind: "permission".into(), ..Default::default() };
        let q = Run { ask: "A or B?".into(), ask_kind: "choice".into(), ask_opts: vec!["A".into(), "B".into()], ..Default::default() };
        let s = Session { id: "w1".into(), ..Default::default() };
        assert_eq!(show(&s, &q, &[]), "w1 正在询问:A or B?\n  1 A\n  2 B\n回答:aca answer w1 <选项号>");
        i18n::with(Lang::En, || {
            assert_eq!(keys_for(claude, &p, "2").unwrap_err(), "a permission prompt takes only yes or no");
            assert_eq!(keys_for(claude, &q, "3").unwrap_err(), "there are only 2 options");
            assert_eq!(show(&s, &q, &[]), "w1 is asking: A or B?\n  1 A\n  2 B\nanswer: aca answer w1 <NUMBER>");
        });
    }

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(String::from).collect()
    }

    #[test]
    fn a_startup_gate_with_numbered_options_is_read_off_the_screen_and_walked_to_with_arrows() {
        // Codex 0.159's trust prompt (a real capture), with other text above it
        let trust = "OpenAI Codex\n\n  Folder access\n  /p/api\n  Trust this folder? Codex can read, edit, and run files here.\n› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit";
        let g = gate(&lines(trust)).unwrap();
        assert_eq!(g.opts, ["Trust and continue", "Quit"]);
        assert_eq!(g.at, 0);
        assert_eq!(g.title, "Folder access · /p/api · Trust this folder? Codex can read, edit, and run files here.");
        assert_eq!(gate_keys(&g, 1), [Key::Enter]);
        assert_eq!(gate_keys(&g, 2), [Key::Down, Key::Enter]);
        // Highlight on the third: move up
        let review = "  Hooks need review\n  1. Review hooks\n  2. Trust all and continue\n› 3. Continue without trusting\n  enter confirm · esc skip";
        let g = gate(&lines(review)).unwrap();
        assert_eq!((g.at, gate_keys(&g, 1)), (2, vec![Key::Up, Key::Up, Key::Enter]));
        let s = Session { id: "w1".into(), ..Default::default() };
        let said = show(&s, &Run::default(), &lines(review));
        assert!(
            said.contains("w1 正在询问:Hooks need review")
                && said.contains("  2 Trust all and continue")
                && said.contains("aca answer w1 <选项号>")
        );
        // Numbers not consecutive, only one, no numbers: not recognized
        assert_eq!(gate(&lines("› 1. a\n  3. b")), None);
        assert_eq!(gate(&lines("› 1. only")), None);
        assert_eq!(gate(&lines("❯ No, exit\n  Yes, I trust this folder")), None);
        // When the hook reported the kind (multiple choice, permission prompt), it stands, without looking at the screen
        let q = Run { ask: "选?".into(), ask_kind: "choice".into(), ask_opts: vec!["A".into(), "B".into()], ..Default::default() };
        assert!(show(&s, &q, &lines(review)).contains("选?"));
    }

    #[test]
    fn what_an_interface_shows_is_the_hooks_report_or_the_gate_and_what_it_can_offer_for_it() {
        let claude = agent::builtin("claude").unwrap();
        let pi = agent::builtin("pi").unwrap();
        let q = Run {
            status: "waiting".into(),
            ask: "用哪种方式存?".into(),
            ask_kind: "choice".into(),
            ask_opts: vec!["SQLite".into(), "JSON 文件".into(), "先不存".into()],
            ..Default::default()
        };
        let a = asking(&q, &[]);
        assert_eq!((a.ask.as_str(), a.kind.as_str(), a.opts.len(), a.gate.is_none()), ("用哪种方式存?", "choice", 3, true));
        assert_eq!(offer(Some(claude), &a), Offer::Number(3));
        // Several questions / multi-select, no options: only in its own screen
        assert_eq!(offer(Some(claude), &asking(&Run { ask_multi: true, ..q.clone() }, &[])), Offer::Nothing);
        assert_eq!(offer(Some(claude), &asking(&Run { ask_opts: vec![], ..q.clone() }, &[])), Offer::Nothing);
        // The hook's report no longer a live wait: nothing to press by
        assert_eq!(asking(&Run { status: "running".into(), ..q.clone() }, &[]).kind, "");
        // A permission prompt: yes / no where the tool's keys are known
        let p = Run { status: "waiting".into(), ask: "Bash: cargo test".into(), ask_kind: "permission".into(), ..Default::default() };
        assert_eq!(offer(Some(claude), &asking(&p, &[])), Offer::YesNo);
        assert_eq!(offer(Some(pi), &asking(&p, &[])), Offer::Nothing);
        assert_eq!(offer(None, &asking(&p, &[])), Offer::Nothing);
        // No kind reported: a gate on the screen, by number
        let trust = lines("  Folder access\n  Trust this folder?\n› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit");
        let g = asking(&Run::default(), &trust);
        assert_eq!((g.kind.as_str(), g.opts.len(), g.gate.as_ref().map(|g| g.at)), ("gate", 2, Some(0)));
        assert_eq!(offer(Some(pi), &g), Offer::Number(2));
        // A kind reported wins over the screen
        assert_eq!(asking(&q, &trust).kind, "choice");
        // Neither: can't tell
        assert_eq!(offer(Some(claude), &asking(&Run { status: "waiting".into(), ..Default::default() }, &[])), Offer::Nothing);
    }

    #[test]
    fn nothing_is_pressed_unless_it_still_asks_what_was_shown() {
        let a = |ask: &str| Asking { ask: ask.into(), kind: "choice".into(), opts: vec!["A".into(), "B".into()], ..Default::default() };
        assert_eq!(still(&a("选 A 还是 B?"), &a("选 A 还是 B?")), Ok(()));
        // Shown A, now it asks B: changed
        assert_eq!(still(&a("选 A 还是 B?"), &a("换个问题?")), Err(Unanswered::Changed));
        // Same words, other options; same gate with the highlight moved
        assert_eq!(still(&a("q"), &Asking { opts: vec!["A".into(), "C".into()], ..a("q") }), Err(Unanswered::Changed));
        let gate = |at| Asking { gate: Some(Gate { title: "t".into(), opts: vec!["x".into(), "y".into()], at }), ..a("t") };
        assert_eq!(still(&gate(0), &gate(1)), Err(Unanswered::Changed));
    }

    #[test]
    fn an_agent_may_only_answer_the_sessions_it_sent_out() {
        let store = Store::memory();
        let add = |id: &str, parent: &str| store.insert(&Session { id: id.into(), parent: parent.into(), ..Default::default() }).unwrap();
        add("lead", "");
        add("w1", "lead");
        add("w1a", "w1");
        add("other", "");
        let get = |id: &str| store.get(id).unwrap();
        assert!(may_answer(&store, "lead", &get("w1")) && may_answer(&store, "lead", &get("w1a")));
        assert!(!may_answer(&store, "w1", &get("lead")) && !may_answer(&store, "lead", &get("other")));
    }

    #[test]
    fn delegation_requires_registered_ids_even_when_a_prefix_resolves() {
        let store = Store::memory();
        store.insert(&Session { id: "leader".into(), ..Default::default() }).unwrap();
        let worker = Session { id: "worker".into(), parent: "lead".into(), ..Default::default() };
        assert!(!may_answer(&store, "lead", &worker));
    }

    #[test]
    fn a_hook_question_keeps_its_screen_and_can_only_be_claimed_once() {
        let mut r = Run {
            status: "waiting".into(),
            ask_kind: "choice".into(),
            ask: "Pick".into(),
            ask_opts: vec!["A".into(), "B".into()],
            run_gen: 1,
            ask_seq: 2,
            ..Default::default()
        };
        let first = lines("Pick\n› 1. A\n  2. B");
        let moved = lines("Pick\n  1. A\n› 2. B");
        let shown = asking(&r, &first);
        assert_ne!(shown, asking(&r, &moved));
        let s = Session { id: "worker".into(), ..Default::default() };
        let pane = |pid| Pane { id: s.id.clone(), agent: true, pane: "%1".into(), pid, ..Default::default() };
        assert_ne!(shown.clone().at(&s, &pane(1)), shown.clone().at(&s, &pane(2)));
        assert!(reserve(&mut r, &first));
        r = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert!(!reserve(&mut r, &moved));
        let next = Run { ask_seq: 3, ..r.clone() };
        assert_ne!(shown, asking(&next, &first));
        assert!(!same_wait(&r, &next));
        assert_ne!(shown, asking(&Run { run_gen: 2, ..r.clone() }, &first));
        r.clear_ask();
        assert!(!reserve(&mut r, &moved));
        r.run_gen += 1;
        assert!(reserve(&mut r, &moved));
    }

    #[test]
    fn filling_agys_command_keeps_the_displayed_confirmation_but_not_the_next_one() {
        let mut r = Run {
            agy: Some(Default::default()),
            agy_confirmation: 1,
            ask_seq: 1,
            status: "waiting".into(),
            ask_kind: "permission".into(),
            ..Default::default()
        };
        let screen = lines("Requesting permission for:\npwd\nRun this command?\n> 1. Yes, run command\n4. No, cancel\n↑/↓ Navigate");
        let shown = asking(&r, &screen);
        assert_eq!(shown.ask, "pwd");
        let blank = r.clone();
        r.ask = "pwd".into();
        r.agy_previous_command = fingerprint("pwd");
        r.ts += 1;
        assert!(same_wait(&blank, &r));
        assert_eq!(shown, asking(&r, &screen));
        r.agy_confirmation += 1;
        assert_ne!(shown, asking(&r, &screen));
        r.ask.clear();
        assert!(asking(&r, &screen).kind.is_empty());
    }
}
