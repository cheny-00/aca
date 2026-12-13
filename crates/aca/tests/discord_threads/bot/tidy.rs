//! The bot's hourly clock: the threads of sessions deleted or archived get archived by themselves, as `/aca tidy` does —
//! archived only, never deleted.
use super::super::{Discord, desk};
use super::{fake_pythons, pinned};
use crate::{Sandbox, write};
use serde_json::{Value, json};
use std::fs;

/// Threads of a live, an archived and a removed session, all open in Discord
fn three_threads(sb: &Sandbox) -> (Discord<'_>, [String; 3]) {
    desk(sb);
    let live = sb.aca(&["new", "fake", &sb.proj(), "-t", "live"]);
    let shelved = sb.aca(&["new", "fake", &sb.proj(), "-t", "shelved", "--hold"]);
    let gone = sb.aca(&["new", "fake", &sb.proj(), "-t", "gone", "--hold"]);
    let discord = Discord::install(sb);
    discord.setting("user", super::ME);
    for (id, thread) in [(&live, "5550"), (&shelved, "5551"), (&gone, "5552")] {
        write(&discord.record(id), thread);
    }
    sb.aca(&["archive", &shelved]);
    sb.aca(&["rm", &gone]);
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    let threads: Vec<Value> = ["5550", "5551", "5552"].iter().map(|id| json!({"id":id,"parent_id":"111"})).collect();
    discord.answer("GET", "guilds/222/threads/active", json!({ "threads": threads }));
    discord.calls();
    (discord, [live, shelved, gone])
}

/// The hourly tick archives the ended sessions' threads (not the live one's), forgets the removed one's, deletes nothing
#[test]
fn the_hourly_tick_archives_the_threads_of_ended_sessions_and_deletes_none() {
    let Some(sb) = Sandbox::new("dbot-tidy-tick") else { return };
    let (discord, [live, shelved, gone]) = three_threads(&sb);
    discord.feed(&[json!({"tick":"tidy"})]);
    let calls = discord.calls();
    let mut urls: Vec<String> = calls.iter().map(|c| format!("{} {}", c[0].as_str().unwrap(), c[1].as_str().unwrap())).collect();
    urls[2..].sort();
    assert_eq!(urls, ["GET channels/111", "GET guilds/222/threads/active", "PATCH channels/5551", "PATCH channels/5552"]);
    assert!(calls[2..].iter().all(|c| c[2] == json!({"archived": true})), "{calls:?}");
    assert!(discord.record(&live).exists() && discord.record(&shelved).exists() && !discord.record(&gone).exists());
    // Nothing more to do: an hour later nothing is archived again
    let threads: Vec<Value> = ["5550"].iter().map(|id| json!({"id":id,"parent_id":"111"})).collect();
    discord.answer("GET", "guilds/222/threads/active", json!({ "threads": threads }));
    discord.feed(&[json!({"tick":"tidy"})]);
    assert!(!discord.urls().iter().any(|u| u.starts_with("PATCH") || u.starts_with("DELETE")));
}

/// The bot itself, against a stand-in discord module whose clock only lets the first hour pass: once the hour is up it
/// archives the ended threads, and asks for the next hour
#[test]
fn the_bot_archives_ended_threads_every_hour() {
    let Some(sb) = Sandbox::new("dbot-tidy-hour") else { return };
    let (discord, _) = three_threads(&sb);
    let (_, system_py) = fake_pythons(&sb);
    let source = r#"import asyncio, json, os
__version__ = os.environ.get("FAKE_DISCORD_VERSION", "PINNED")
log = os.environ["FAKE_DISCORD_LOG"]
real_sleep = asyncio.sleep
hours = []
async def sleep(secs, *args, **kw):
    # The bot's clocks: each wait is noted; the first hour passes at once, the second is waited for (and marked), the rest wait
    with open(log + ".sleeps", "a") as f:
        f.write(f"{secs}\n")
    if secs == 600:
        hours.append(secs)
        if len(hours) == 1:
            return await real_sleep(0)
        open(log + ".hour2", "w").close()
    await real_sleep(1000)
asyncio.sleep = sleep
class DiscordException(Exception): pass
class LoginFailure(DiscordException): pass
class PrivilegedIntentsRequired(DiscordException): pass
class Intents:
    @classmethod
    def none(cls): return cls()
class Client:
    def __init__(self, *, intents, **options):
        self.intents, self.options = intents, options
    async def setup_hook(self): pass
    def run(self, token, **kw):
        asyncio.run(self.feed())
    async def feed(self):
        await self.setup_hook()
        for _ in range(500):
            if os.path.exists(log + ".hour2"):
                break
            await real_sleep(0.02)
        await self.on_disconnect()
"#;
    write(&sb.home.join("fakepy/discord/__init__.py"), &source.replace("PINNED", pinned()));
    write(&sb.home.join("feed"), "");
    let out = discord.bot(&system_py, &[]);
    assert!(out.status.success(), "{out:?}");
    let log = sb.home.join("discord.log");
    assert!(fs::exists(log.with_extension("log.hour2")).unwrap(), "{out:?}");
    let sleeps = fs::read_to_string(log.with_extension("log.sleeps")).unwrap();
    assert!(sleeps.lines().filter(|l| *l == "600").count() >= 2, "{sleeps}");
    let mut patched: Vec<String> = discord.urls().into_iter().filter(|u| u.starts_with("PATCH ")).collect();
    patched.sort();
    assert_eq!(patched, ["PATCH channels/5551", "PATCH channels/5552"]);
    assert!(!super::walk_has_pycache(&sb.home), "bytecode written next to the plugin");
}
