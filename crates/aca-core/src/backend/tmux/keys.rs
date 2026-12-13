//! The keys aca binds on the tmux server itself (not in tmux.conf): Ctrl+Q to go back, and hotkeys (plugins' and aca's own
//! `[keys]`). Bound so they only act in aca's sessions; in other sessions the key goes through to the program inside.

use super::run;
use crate::backend::{Fill, HOTKEY_MARK, Hotkey};
use crate::paths::Res;
use crate::tr;

/// The command tmux runs for a hotkey: tmux's run-shell fills in the `#{…}` with the session, terminal and pane the key was
/// pressed in
fn command(h: &Hotkey) -> String {
    let fill: Vec<&str> = h
        .fill
        .iter()
        .map(|f| match f {
            Fill::Session => "--session '#{@aca_id}'",
            Fill::Client => "--client '#{client_name}'",
            Fill::Pane => "--pane '#{pane_id}'",
        })
        .collect();
    if fill.is_empty() { h.run.clone() } else { format!("{} {}", h.run, fill.join(" ")) }
}

/// (key, command) for each wanted hotkey
fn commands(want: &[Hotkey]) -> Vec<(String, String)> {
    want.iter().map(|h| (h.key.clone(), command(h))).collect()
}

const DETACH_KEY: &str = "C-q";
/// Sessions where pressing it gets you back: those marked `@aca_id`, and those named by agent-deck
const DETACH_IN: &str = "#{||:#{m:agentdeck_*,#{session_name}},#{?@aca_id,1,0}}";
/// `after-bind-key` is an array, and aca takes only this slot: what you or agent-deck hook in sit in other slots and
/// aren't touched
const DETACH_HOOK: &str = "after-bind-key[222]";
/// In the hook: the key just bound is this one, and it's agent-deck's version (recognizes its own session names, not
/// `@aca_id`). Your own bindings to something else don't count
const DECK_BOUND: &str =
    "#{&&:#{==:#{hook_argument_0},C-q},#{&&:#{m:*agentdeck_*,#{hook_arguments}},#{==:#{m:*@aca_id*,#{hook_arguments}},0}}}";

/// Ctrl+Q gets you back after going in. The key is bound on the tmux server (no prefix): detach in aca's sessions, and in
/// other sessions the key goes through to the program inside. agent-deck binds this key too, recognizing only sessions it
/// named (`agentdeck_*`) and swallowing the key in others — once an adopted session is renamed, it stops working there.
/// So its binding is replaced with one that recognizes both; a different binding of your own is left alone. The binding
/// isn't in tmux.conf: a server restart or agent-deck starting another session wipes it, so it's redone after creating a
/// session and before going into one. When agent-deck starts a session while you're already inside one (it binds once per
/// session it starts), none of those points come up: a hook is set so tmux switches it back the moment it binds. Going in
/// waits for this to finish: one list-keys to see the current state, and one tmux call for all the changes. `hotkeys`: the
/// hotkeys plugins want (`plugin::hotkey_binds`), asked only once tmux answers
pub(super) fn bind_detach(hotkeys: impl FnOnce() -> Option<Vec<Hotkey>>) {
    let Ok(keys) = run(&["list-keys"]) else { return };
    let mut cmds = detach_changes(&keys);
    // The hotkeys plugins want aren't in tmux.conf either: fill them in along with it
    if let Some(want) = hotkeys() {
        cmds.extend(hotkey_changes(&keys, &commands(&want)).0);
    }
    let _ = run(&cmds.join(&";".to_string()));
}

/// The commands Ctrl+Q needs. The hook is set every time (checking whether it's there costs as much as setting it); the
/// key is bound only if it isn't this version. The hook goes first: when one command in a chain fails, tmux skips the rest
fn detach_changes(keys: &str) -> Vec<Vec<String>> {
    let s = |x: &str| x.to_string();
    let again = format!("bind-key -n {DETACH_KEY} if-shell -F '{DETACH_IN}' detach-client 'send-keys {DETACH_KEY}'");
    let mut cmds = vec![vec![s("set-hook"), s("-g"), s(DETACH_HOOK), format!("if-shell -F \"{DECK_BOUND}\" \"{again}\"")]];
    if rebind(bound(keys, DETACH_KEY)) {
        let bind = ["bind-key", "-n", DETACH_KEY, "if-shell", "-F", DETACH_IN, "detach-client"];
        cmds.push(bind.into_iter().map(s).chain([format!("send-keys {DETACH_KEY}")]).collect());
    }
    cmds
}

/// Hotkeys are only intercepted in aca's sessions
const HOTKEY_IN: &str = "#{?@aca_id,1,0}";
/// Bound in these key tables: normally (root), and while scrolling back (copy-mode; with vi keys, copy-mode-vi). A key
/// written `prefix <key>` goes in the prefix table alone (tmux uses it while scrolling back too)
const HOTKEY_TABLES: [&str; 4] = ["root", "copy-mode", "copy-mode-vi", "prefix"];
/// How a hotkey after tmux's prefix key is written: `prefix b`
pub const PREFIX_KEY: &str = "prefix ";
/// Not allowed as hotkeys: Ctrl+Q is aca's own (going back); the rest mean something else in a terminal (interrupt, end
/// of file, suspend, Enter, Tab, newline, backspace). Not with Alt added either (`C-M-c`): before the binding is back in
/// place (tmux just restarted), that key reaches the agent as Esc plus Ctrl+C
const HOTKEYS_TAKEN: &[&str] = &["C-q", "C-c", "C-d", "C-z", "C-m", "C-i", "C-j", "C-h"];

/// Keys that can be hotkeys (tmux key names), or one after tmux's prefix key (`prefix b`). A bare character isn't allowed
/// without the prefix: it would swallow what you type in the session. The final character can only be a lowercase letter, a digit or one of `, . / = -` (plus `]` `^` with Ctrl
/// alone): others need escaping in tmux's key table, and Alt with an uppercase letter, `[` or `]` sends what's the start
/// of another terminal sequence (ESC O, ESC [, ESC ])
pub fn hotkey_ok(k: &str) -> Res<()> {
    // After tmux's prefix key (`prefix b`): nothing typed is swallowed, so a plain character is fine too
    if let Some(after) = k.strip_prefix(PREFIX_KEY) {
        let after = after.trim();
        if after.is_empty() || after.contains(char::is_whitespace) || after.contains(['"', '\'', '\\', ';', '#']) {
            return Err(tr!(
                "前缀键之后应写一个 tmux 键名(prefix b、prefix C-y):「{k}」",
                "after prefix comes one tmux key name (prefix b, prefix C-y): “{k}”"
            ));
        }
        return Ok(());
    }
    let f = k
        .strip_prefix('F')
        .is_some_and(|n| !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()) && matches!(n.parse(), Ok(1..=12u8)));
    let (last, ctrl_only) = match ["C-M-", "M-"].iter().find_map(|p| k.strip_prefix(p)) {
        Some(c) => (c, false),
        None => (k.strip_prefix("C-").unwrap_or_default(), true),
    };
    let fits = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || ",./=-".contains(c) || (ctrl_only && "]^".contains(c));
    let chord = last.len() == 1 && last.chars().all(fits);
    if !f && !chord {
        return Err(tr!(
            "热键应写为带 Ctrl / Alt 的 tmux 键名(C-]、M-y、C-M-y)或 F1–F12:「{k}」",
            "a hotkey is a tmux key name with Ctrl / Alt (C-], M-y, C-M-y) or F1–F12: “{k}”"
        ));
    }
    if HOTKEYS_TAKEN.contains(&k.replacen("C-M-", "C-", 1).as_str()) {
        return Err(tr!(
            "{k} 不能用作热键(已被 aca 占用,或在终端中另有含义)",
            "{k} can't be a hotkey (aca's own, or it means something to the terminal)"
        ));
    }
    Ok(())
}

/// Which key tables a wanted hotkey goes in, and its name in them: `prefix b` → the prefix table, `b`
fn hotkey_in<'a>(want: &'a str, table: &str) -> Option<&'a str> {
    match want.strip_prefix(PREFIX_KEY) {
        Some(k) => (table == "prefix").then_some(k.trim()),
        None => (table != "prefix").then_some(want),
    }
}

/// Plugin hotkeys (the manifest's `[[hotkeys]]`), done the same way as Ctrl+Q: bound on the tmux server, no prefix; in
/// aca's sessions the command runs, in other sessions the key goes through to the program inside (one after the prefix
/// key, `prefix b`, does nothing there). `want`: (key, shell
/// command to run on press — carrying [`HOTKEY_MARK`], with `#{…}` inside expanded by tmux). Keys aca bound before that
/// nobody wants now are unbound; keys someone else bound (your tmux.conf, tmux's defaults) are left alone. Returns the
/// keys that couldn't be bound in the normal key table (the prefix table, for a `prefix` one). tmux not running: does nothing
pub(super) fn bind_hotkeys(want: &[Hotkey]) -> Vec<String> {
    let Ok(keys) = run(&["list-keys"]) else { return vec![] };
    let (cmds, held) = hotkey_changes(&keys, &commands(want));
    if !cmds.is_empty() {
        // All in one call: a lone `;` between commands
        let _ = run(&cmds.join(&";".to_string()));
    }
    held
}

/// Which tmux commands turn the current key tables (`list-keys` output) into `want`; plus the keys in the normal key table
/// someone else holds
fn hotkey_changes(keys: &str, want: &[(String, String)]) -> (Vec<Vec<String>>, Vec<String>) {
    let s = |x: &str| x.to_string();
    let (mut cmds, mut held) = (vec![], vec![]);
    for table in HOTKEY_TABLES {
        let now: Vec<(&str, &str)> = bindings(keys, table).collect();
        let here: Vec<(&String, &str, &String)> = want.iter().filter_map(|(w, sh)| Some((w, hotkey_in(w, table)?, sh))).collect();
        for (k, _) in now.iter().filter(|(k, c)| c.contains(HOTKEY_MARK) && !here.iter().any(|(_, w, _)| same_key(w, k))) {
            cmds.push(vec![s("unbind-key"), s("-T"), s(table), s(k)]);
        }
        for (want, k, sh) in here {
            match now.iter().find(|(b, _)| same_key(b, k)) {
                Some((_, c)) if !c.contains(HOTKEY_MARK) => {
                    if table == "root" || table == "prefix" {
                        held.push(want.clone());
                    }
                }
                Some((_, c)) if plain(c).contains(&plain(sh)) => {}
                _ => {
                    let go = format!("run-shell -b {}", quote(sh));
                    let mut c = vec![s("bind-key"), s("-T"), s(table), s(k), s("if-shell"), s("-F"), s(HOTKEY_IN), go];
                    // Normally: not an aca session, so the key goes through as is. While scrolling back, or after the prefix key,
                    // there's no "going through"
                    if table == "root" {
                        c.push(format!("send-keys {k}"));
                    }
                    cmds.push(c);
                }
            }
        }
    }
    (cmds, held)
}

/// Each binding in one key table from `list-keys`: (key, the command part)
fn bindings<'a>(keys: &'a str, table: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
    keys.lines().filter_map(move |l| {
        let (t, rest) = l.split_once("-T")?.1.trim_start().split_once(char::is_whitespace)?;
        let (k, cmd) = rest.trim_start().split_once(char::is_whitespace)?;
        (t == table).then(|| (k, cmd.trim_start()))
    })
}

/// Whether two keys are the same: the order of modifiers doesn't matter. Debian 12's tmux 3.3a and Ubuntu 24.04's 3.4
/// print `C-M-y` as `M-C-y` in `list-keys` (newer tmux on the Mac prints it as written), so comparing literally would
/// recognize neither aca's own bindings nor yours
fn same_key(a: &str, b: &str) -> bool {
    key_parts(a) == key_parts(b)
}

/// (which modifiers C / M / S are held, the remaining key). `M--` is Alt plus minus: the last piece isn't split further
fn key_parts(k: &str) -> ([bool; 3], &str) {
    let mut mods = [false; 3];
    let mut rest = k;
    while rest.len() > 2 {
        let i = match rest.get(..2) {
            Some("C-") => 0,
            Some("M-") => 1,
            Some("S-") => 2,
            _ => break,
        };
        mods[i] = true;
        rest = &rest[2..];
    }
    (mods, rest)
}

/// Writes text as one argument of a tmux command (inside double quotes, `\` `"` `$` are escaped)
fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        if matches!(c, '\\' | '"' | '$') {
            out.push('\\');
        }
        out.push(c);
    }
    out + "\""
}

/// Strips quotes and escapes: `list-keys` prints commands quoted differently from how they were bound, so comparisons
/// ignore them
fn plain(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '\\' | '"' | '\'')).collect()
}

/// The command this key is bound to in the normal key table, from `list-keys` (the command part of
/// `bind-key [-r] -T root C-q <command> …`)
fn bound<'a>(keys: &'a str, key: &str) -> Option<&'a str> {
    bindings(keys, "root").find(|(k, _)| same_key(k, key)).map(|(_, cmd)| cmd)
}

/// Not bound, bound by agent-deck, bound by an older aca (condition changed) → bind; already this version, or bound by
/// someone else → leave alone
fn rebind(now: Option<&str>) -> bool {
    match now {
        None => true,
        Some(c) if c.contains(DETACH_IN) => false,
        Some(c) => c.contains("agentdeck_") || c.contains("@aca_id"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hotkey_command_ends_with_what_tmux_fills_in_about_where_the_key_was_pressed() {
        let h = |run: &str, fill: &[Fill]| command(&Hotkey { key: "C-]".into(), run: run.into(), fill: fill.to_vec() });
        // The words aca bound before the interface existed: unchanged, so bindings already there are recognized as this version
        assert_eq!(
            h("'/bin/aca' plugin pane aca.copy pick --hotkey C-]", &[Fill::Session, Fill::Client]),
            "'/bin/aca' plugin pane aca.copy pick --hotkey C-] --session '#{@aca_id}' --client '#{client_name}'"
        );
        assert_eq!(
            h("'/bin/aca' ui --ref --hotkey 'prefix b'", &[Fill::Client, Fill::Pane]),
            "'/bin/aca' ui --ref --hotkey 'prefix b' --client '#{client_name}' --pane '#{pane_id}'"
        );
        assert_eq!(h("true", &[]), "true");
    }

    #[test]
    fn hotkeys_are_bound_where_free_rebound_when_changed_and_unbound_when_nobody_wants_them() {
        let sh = |pane: &str, key: &str| {
            format!("'/bin/aca' plugin pane aca.copy {pane} {HOTKEY_MARK} {key} --session '#{{@aca_id}}' --client '#{{client_name}}'")
        };
        let want = vec![("C-]".to_string(), sh("pick", "C-]"))];
        // Nothing bound: one binding in each of the three key tables; in the normal one, non-aca sessions get the key passed
        // through
        let (cmds, held) = hotkey_changes("bind-key    -T root         M-.   next-window\n", &want);
        assert!(held.is_empty());
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0][..7], ["bind-key", "-T", "root", "C-]", "if-shell", "-F", HOTKEY_IN]);
        assert_eq!(cmds[0][7], format!("run-shell -b \"{}\"", sh("pick", "C-]")));
        assert_eq!((cmds[0][8].as_str(), cmds[1].len(), cmds[2][2].as_str()), ("send-keys C-]", 8, "copy-mode-vi"));
        // This is what tmux prints (quoted differently): already this binding, no need to bind again
        let line = |table: &str, key: &str, pane: &str| {
            format!(
                "bind-key    -T {table} {key}  if-shell -F \"#{{?@aca_id,1,0}}\" \"run-shell -b \\\"'/bin/aca' plugin pane aca.copy {pane} --hotkey {key} --session '#{{@aca_id}}' --client '#{{client_name}}'\\\"\" \"send-keys {key}\"\n"
            )
        };
        let all = |key: &str, pane: &str| HOTKEY_TABLES[..3].iter().map(|t| line(t, key, pane)).collect::<String>();
        assert_eq!(hotkey_changes(&all("C-]", "pick"), &want), (vec![], vec![]));
        // Pane to open changed: rebind. Key changed: unbind the old, bind the new. Nobody wants it any more: unbind all
        assert_eq!(hotkey_changes(&all("C-]", "old"), &want).0.len(), 3);
        let (cmds, _) = hotkey_changes(&all("M-y", "pick"), &want);
        assert_eq!(cmds.iter().filter(|c| c[0] == "unbind-key" && c[3] == "M-y").count(), 3);
        assert_eq!(cmds.iter().filter(|c| c[0] == "bind-key" && c[3] == "C-]").count(), 3);
        let (cmds, _) = hotkey_changes(&all("C-]", "pick"), &[]);
        assert_eq!(
            cmds,
            HOTKEY_TABLES[..3].iter().map(|t| vec!["unbind-key".to_string(), "-T".into(), t.to_string(), "C-]".into()]).collect::<Vec<_>>()
        );
        // Your own binding (even one opening an aca pane): left alone, and the one in the normal key table is reported
        let yours =
            "bind-key -T root C-] run-shell -b \"aca plugin pane aca.note pad\"\nbind-key -T copy-mode-vi C-] send-keys -X cancel\n";
        let (cmds, held) = hotkey_changes(yours, &want);
        assert_eq!(held, ["C-]"]);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0][2], "copy-mode");
        assert!(hotkey_changes(yours, &[]).0.is_empty());
        assert_eq!(quote("a \"b\" $c \\"), "\"a \\\"b\\\" \\$c \\\\\"");
    }

    #[test]
    fn a_hotkey_after_the_prefix_key_goes_in_the_prefix_table_alone() {
        let sh = format!("'/bin/aca' ui --ref {HOTKEY_MARK} 'prefix b' --client '#{{client_name}}' --pane '#{{pane_id}}'");
        let want = vec![("prefix b".to_string(), sh.clone())];
        // Nothing passed through outside aca's sessions: after the prefix key there's nothing to pass on
        let (cmds, held) = hotkey_changes("bind-key -T prefix d detach-client\n", &want);
        assert!(held.is_empty());
        assert_eq!(
            cmds,
            [vec![
                "bind-key".to_string(),
                "-T".into(),
                "prefix".into(),
                "b".into(),
                "if-shell".into(),
                "-F".into(),
                HOTKEY_IN.into(),
                format!("run-shell -b {}", quote(&sh))
            ]]
        );
        // Already bound; a plain b in the normal key table is someone else's and not touched
        let ours = format!(
            "bind-key -T prefix b if-shell -F \"#{{?@aca_id,1,0}}\" \"run-shell -b \\\"{sh}\\\"\"\nbind-key -T root b send-keys x\n"
        );
        assert_eq!(hotkey_changes(&ours, &want), (vec![], vec![]));
        // Changed back to a key without the prefix: the prefix one is unbound
        let (cmds, _) = hotkey_changes(&ours, &[("C-M-b".to_string(), sh.clone())]);
        assert!(cmds.iter().any(|c| c[..4] == ["unbind-key", "-T", "prefix", "b"]));
        assert_eq!(cmds.iter().filter(|c| c[0] == "bind-key").count(), 3);
        // You already use prefix b: left alone and reported under its full name
        assert_eq!(hotkey_changes("bind-key -T prefix b source-file x\n", &want), (vec![], vec!["prefix b".to_string()]));
    }

    #[test]
    fn an_older_tmux_listing_the_modifiers_the_other_way_round_still_names_the_same_key() {
        assert!(same_key("C-M-y", "M-C-y") && same_key("C-q", "C-q") && same_key("M--", "M--"));
        assert!(!same_key("C-y", "M-y") && !same_key("C-M-y", "C-y") && !same_key("M--", "M-"));
        let sh = format!("'/bin/aca' next {HOTKEY_MARK} C-M-n --session '#{{@aca_id}}' --client '#{{client_name}}'");
        let want = vec![("C-M-n".to_string(), sh.clone())];
        // tmux 3.4 prints aca's C-M-n as M-C-n: recognized as aca's, neither unbound nor rebound
        let ours = HOTKEY_TABLES[..3]
            .iter()
            .map(|t| format!("bind-key -T {t} M-C-n if-shell -F \"#{{?@aca_id,1,0}}\" \"run-shell -b \\\"{sh}\\\"\" \"send-keys C-M-n\"\n"))
            .collect::<String>();
        assert_eq!(hotkey_changes(&ours, &want), (vec![], vec![]));
        // Yours on C-M-n is also printed as M-C-n: left alone and reported; the two scroll-back tables are free, so bind there
        let (cmds, held) = hotkey_changes("bind-key -T root M-C-n display-message mine\n", &want);
        assert_eq!(held, ["C-M-n"]);
        assert_eq!(cmds.iter().map(|c| c[2].as_str()).collect::<Vec<_>>(), ["copy-mode", "copy-mode-vi"]);
    }

    #[test]
    fn ctrl_q_is_taken_from_agent_deck_but_not_from_you() {
        let line = |cmd: &str| {
            format!("bind-key    -T root         M-.   next-window\nbind-key -r -T root         C-q                       {cmd}\n")
        };
        assert_eq!(bound(&line("detach-client"), "C-q"), Some("detach-client"));
        assert_eq!(bound("bind-key  -T root M-. next-window\n", "C-q"), None);
        assert!(rebind(None));
        // agent-deck's binding: only recognizes sessions it named
        let deck = line("if-shell -F \"#{m:agentdeck_*,#{session_name}}\" detach-client ''");
        assert!(rebind(bound(&deck, "C-q")));
        // Already this version: no need to bind again
        let ours = line(&format!("if-shell -F \"{DETACH_IN}\" detach-client \"send-keys C-q\""));
        assert!(!rebind(bound(&ours, "C-q")));
        // The version from before the condition changed: replace it
        assert!(rebind(bound(&line("if-shell -F \"#{@aca_id}\" detach-client"), "C-q")));
        // Your own binding
        assert!(!rebind(bound(&line("display-popup -E htop"), "C-q")));
        // All key tables are read: C-q in other tables doesn't count
        assert_eq!(bound("bind-key -T copy-mode C-q send-keys -X cancel\n", "C-q"), None);
        // The hook is set every time, first; if the key is already this version it isn't bound again
        let first = |cmds: &[Vec<String>]| cmds.iter().map(|c| c[0].clone()).collect::<Vec<_>>();
        assert_eq!(first(&detach_changes(&ours)), ["set-hook"]);
        assert_eq!(first(&detach_changes(&deck)), ["set-hook", "bind-key"]);
        assert_eq!(detach_changes(&deck)[1].last().map(String::as_str), Some("send-keys C-q"));
    }
}
