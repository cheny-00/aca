# aca.discord's bot: the bot command (`aca plugin run aca.discord.bot`), through pull.sh. discord.py keeps the gateway
# connection (heartbeat, resume, reconnects); every event the handler takes goes to handle() in aca_discord.py as the JSON
# Discord sent, and is answered there over REST. Alongside: `aca events -f` for the typing indicator, and the heartbeat
# that tells the minute timer to stand aside.
# discord.py lives in the plugin's own venv ($ACA_PLUGIN_STATE_DIR/venv), made here with the pinned version (see ensure);
# then this script runs again under the venv's python. Kept running as the plugin's service ([[services]] run = "bot").
import asyncio
import json
import logging
import os
import shutil
import signal
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor

# Nothing written into the plugin directory: aca rewrites a first-party one whose files changed
sys.dont_write_bytecode = True
import aca_discord as h  # noqa: E402

# The gateway events the handler takes
WANTED = ("READY", "RESUMED", "MESSAGE_CREATE", "INTERACTION_CREATE")
# A failed install isn't tried again for this long (a service is started again 10 seconds after it exits)
RETRY = 600
# How often the threads that are due get archived (as /aca tidy does): an idle one is due 2 hours after its last word, so it
# goes within 10 minutes of that
TIDY_EVERY = 600
# How long the bot, once its connection is closed for good, waits for the interactions it's still answering
ANSWERING = 10
tr = h.tr
follower = []
answering = []


def fail(text):
    h.note(text)
    stop(1)


def stop(code):
    for p in follower:
        if p.poll() is None:
            p.terminate()
    sys.stdout.flush()
    os._exit(code)


def importable():
    try:
        import discord
    except ImportError:
        return False
    return getattr(discord, "__version__", "") == h.DISCORD_PY


def clear_venv():
    venv = h.venv_dir()
    if venv.is_dir() and not venv.is_symlink():
        shutil.rmtree(venv)
    elif venv.exists() or venv.is_symlink():
        venv.unlink()


def attempt(base, wheels_only):
    # A fresh venv from this Python with discord.py in it; "" when that worked, otherwise why not
    clear_venv()
    pip = [str(h.venv_python()), "-m", "pip", "install", "--disable-pip-version-check", "--quiet"]
    # Prebuilt wheels only: fails at once instead of compiling (aiohttp has no wheel for a Python newer than it)
    pip += ["--only-binary=:all:"] if wheels_only else []
    for step in ([base, "-m", "venv", str(h.venv_dir())], pip + ["discord.py==" + h.DISCORD_PY]):
        try:
            found = subprocess.run(step, capture_output=True, text=True, stdin=subprocess.DEVNULL)
            out = found.stderr.strip() or found.stdout.strip() or f"exit {found.returncode}"
            ok = found.returncode == 0
        except OSError as err:
            ok, out = False, str(err)
        if not ok:
            reason = out.splitlines()[-1]
            return tr(f"用 {base} 安装 discord.py {h.DISCORD_PY} 失败:{reason}",
                      f"installing discord.py {h.DISCORD_PY} with {base} failed: {reason}")
    if h.installed() != h.DISCORD_PY:
        return tr(f"用 {base} 安装后仍无法导入 discord.py {h.DISCORD_PY}",
                  f"discord.py {h.DISCORD_PY} can't be imported after installing it with {base}")
    return ""


def install():
    # Each Python in turn (h.pythons()); a failed venv is removed before the next. Every attempt's error goes to the
    # plugin log, and after all failed the same Pythons aren't tried again for RETRY (the same errors are noted, at most
    # once an hour); another python setting is tried at once
    marker = h.state / "venv-failed"
    tried, problems = h.pythons(), []
    try:
        last = json.loads(h.read(marker) or "{}")
    except ValueError:
        last = {}
    recent = isinstance(last, dict) and isinstance(last.get("at"), (int, float)) and time.time() - last["at"] < RETRY
    if recent and last.get("tried") == [base for base, _ in tried]:
        why = last.get("why")
        for text in why if isinstance(why, list) else [str(why or "")]:
            h.note(str(text))
        stop(1)
    for base, wheels_only in tried:
        why = attempt(base, wheels_only)
        if not why:
            h.save(h.state / "venv-python", json.dumps({"python": base}))
            marker.unlink(missing_ok=True)
            return
        h.note(why)
        problems.append(why)
        clear_venv()
    if not tried:
        problems.append(tr("找不到用来建 venv 的 Python:在 python 设置里指定一个", "no Python to make the venv with: name one in the python setting"))
        h.note(problems[-1])
    h.save(marker, json.dumps({"at": time.time(), "why": problems, "tried": [base for base, _ in tried]}))
    stop(1)


def ensure():
    # The bot runs under its venv's python, with the pinned discord.py: the venv is made when it's missing, holds another
    # version, or was made with another Python than the python setting names; then this script runs again in it
    if os.environ.get("ACA_DISCORD_VENV") == "1":
        if importable():
            return
        fail(tr(f"{h.venv_dir()} 中的 discord.py 不是 {h.DISCORD_PY}", f"the discord.py in {h.venv_dir()} isn't {h.DISCORD_PY}"))
    chosen = os.environ.get("ACA_SETTING_PYTHON", "").strip()
    if h.installed() != h.DISCORD_PY or chosen and h.venv_record().get("python") != os.path.expanduser(chosen):
        install()
    os.environ["ACA_DISCORD_VENV"] = "1"
    py = str(h.venv_python())
    os.execv(py, [py, "-B", os.path.abspath(__file__)] + sys.argv[1:])


def safely(fn, *args):
    # One event failing doesn't stop the bot; what failed goes to the plugin log
    try:
        fn(*args)
    except Exception as err:
        h.note(str(err) or type(err).__name__)


def follow():
    # aca's own events, for the typing indicator
    while True:
        try:
            # Holding only its own pipe: whoever waits on the bot's output isn't kept waiting by it
            p = subprocess.Popen([h.aca, "events", "-f"], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                 stderr=subprocess.DEVNULL, text=True)
        except OSError as err:
            h.note(str(err))
            time.sleep(30)
            continue
        follower[:] = [p]
        for line in p.stdout:
            try:
                ev = json.loads(line)
            except ValueError:
                continue
            if isinstance(ev, dict):
                safely(h.handle, ev)
        p.wait()
        time.sleep(5)


class Note(logging.Handler):
    # discord.py's warnings and errors, each kind at most once an hour
    def emit(self, record):
        h.note(record.getMessage(), key=str(record.msg))


def run():
    import discord

    pool = ThreadPoolExecutor(max_workers=4)
    online = threading.Event()

    async def later(fn, *args):
        await asyncio.get_running_loop().run_in_executor(pool, safely, fn, *args)

    class Bot(discord.Client):
        async def setup_hook(self):
            loop = asyncio.get_running_loop()
            loop.create_task(self.every(30, lambda: online.is_set() and h.beat()))
            loop.create_task(self.every(8, h.typing_tick))
            loop.create_task(self.every(60, h.projects_tick))
            loop.create_task(self.every(TIDY_EVERY, h.tidy_tick))

        async def every(self, secs, fn):
            while True:
                await asyncio.sleep(secs)
                await later(fn)

        async def on_socket_raw_receive(self, msg):
            if isinstance(msg, bytes):
                msg = msg.decode("utf-8", "replace")
            try:
                payload = json.loads(msg)
            except ValueError:
                return
            if not isinstance(payload, dict) or payload.get("op") != 0 or payload.get("t") not in WANTED:
                return
            if payload["t"] in ("READY", "RESUMED"):
                online.set()
            if payload["t"] == "INTERACTION_CREATE":
                # Discord waits 3 seconds for its answer: a thread of its own at once, never queued in the pool behind
                # typing, the clocks, or the messages being taken in
                t = threading.Thread(target=safely, args=(h.handle, payload), daemon=True)
                answering[:] = [a for a in answering if a.is_alive()] + [t]
                t.start()
                return
            await later(h.handle, payload)

        async def on_disconnect(self):
            online.clear()

    intents = discord.Intents.none()
    intents.guilds = True
    intents.guild_messages = True
    intents.message_content = True
    threading.Thread(target=follow, daemon=True).start()
    signal.signal(signal.SIGTERM, lambda *_: stop(0))
    try:
        Bot(intents=intents, enable_debug_events=True, max_messages=None).run(
            h.token, log_handler=Note(), log_level=logging.WARNING)
    except discord.LoginFailure:
        fail(tr("Discord 不接受这个 token:检查 token 设置", "Discord didn't accept the token: check the token setting"))
    except discord.PrivilegedIntentsRequired:
        fail(tr("请在 Discord 开发者后台为 bot 打开 Message Content Intent",
                "Turn on Message Content Intent for the bot in the Discord developer portal"))
    except Exception as err:
        fail(f"{type(err).__name__}: {err}")
    # Closed for good: what's being answered is answered first
    deadline = time.time() + ANSWERING
    for t in list(answering):
        t.join(max(0, deadline - time.time()))
    stop(0)


def main():
    h.ready("bot")
    # Acts for you, not for whichever session started it
    os.environ["ACA_SESSION_ID"] = ""
    ensure()
    run()


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, RuntimeError) as error:
        fail(str(error))
