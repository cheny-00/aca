//! `aca ui --ref` (what the `[keys] ref` hotkey runs, the prefix key then b by default): pops up the list on the terminal the key was
//! pressed in; ⏎ puts the highlighted session's reference — the two lines `B` copies (see `data::reference`) — into the pane
//! you were typing in: pasted, no Enter, so you go on writing around it (see `App::insert_to`). Laid out like Ctrl+\: on the
//! right, the pane stays in sight; full screen on a window under 120 columns

use aca_core::backend::{self, Here, Open, Place, Program, Size, Want};
use aca_core::{t, tr};

/// `args`: what's left of `aca ui --ref …` after `--client` was taken. Errors go on the status bar of that client (pressed in
/// tmux, there's no terminal to print to)
pub fn run(args: &mut Vec<String>) -> anyhow::Result<()> {
    let pane = crate::take_opt(args, "--pane");
    // Carried by the bound command (marks it as aca's, see `backend::HOTKEY_MARK`)
    let _ = crate::take_opt(args, "--hotkey");
    if let Some(a) = args.iter().find(|a| *a != "--ref") {
        anyhow::bail!("{}", tr!("aca ui --ref 不支持 {a}", "aca ui --ref has no {a}"));
    }
    let client = crate::data::client().map(String::from);
    if let Err(e) = open(pane, client.clone()) {
        match &client {
            Some(c) => aca_core::backend::get().notify(Some(c), &e),
            None => anyhow::bail!("{e}"),
        }
    }
    Ok(())
}

/// Pops up the list for picking. pane / client unset: this terminal's, when run inside tmux
fn open(pane: Option<String>, client: Option<String>) -> Result<(), String> {
    let b = backend::get();
    let pane = pane.or_else(|| b.self_pane());
    let client = client.or_else(|| (b.here() != Here::Outside).then(|| b.client(None).map(|c| c.name).unwrap_or_default()));
    let (Some(pane), Some(client)) = (pane, client.filter(|c| !c.is_empty())) else {
        return Err(t!("aca ui --ref 需要在 tmux 中运行", "aca ui --ref runs inside tmux").into());
    };
    let wide = b.client(Some(&client)).is_some_and(|c| c.width >= 120);
    let q = aca_core::agent::sh_quote;
    let ui = format!("{} ui --client {} --insert {}", q(&aca_core::agent::self_exe()), q(&client), q(&pane));
    let place = Place::Popup { client: Some(&client), title: None, size: if wide { Size::Right(56) } else { Size::Full } };
    b.open(&Open { place, dir: "", env: &[], run: Program::Line(&ui), want: Want::Done, own: None }).map(drop)
}
