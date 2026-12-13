# aca.discord, bot mode: post.sh and pull.sh hand over here once token and channel are set.
#   aca_discord.py post [test]   an event (or a test message): to the main channel or the session's thread
#   aca_discord.py [pull]        the timer: what you said in the main channel goes to the desk, in a thread to its session
#   aca_discord.py check         what the bot can see, for setting it up
#   aca_discord.py event         JSON lines on stdin, each handled as the bot handles it: a gateway event as Discord sent
#                                it, an aca event (for the typing indicator), {"tick": "typing"} (the bot's 8-second clock)
#                                or {"tick": "tidy"} (its 10-minute one)
#   aca_discord.py tidy          the desk's tool: archive the threads that are due now (ACA_ARG_SESSIONS: only those
#                                sessions' threads)
# bot.py keeps the gateway connection with discord.py and calls handle() here for each event it gets. Everything Discord is
# told goes through api() (curl + REST), so this file is standard library only, and nothing newer than Python 3.8 has
# (macOS ships 3.9, Ubuntu 22.04 3.10).
import fcntl
import functools
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
import unicodedata
from contextlib import contextmanager, nullcontext
from pathlib import Path

if sys.version_info < (3, 8):
    print("aca.discord: needs Python 3.8 or later")
    sys.exit(1)

# The discord.py bot.py installs into the plugin's venv: the newest release when this was written, still for Python 3.8+
DISCORD_PY = "2.7.1"
# What the venv is made with when the python setting is empty and python3 from PATH can't install it: the system's own
# (3.9 on macOS, for which every dependency has a prebuilt wheel)
SYSTEM_PYTHON = "/usr/bin/python3"

env = os.environ
token = env.get("ACA_SETTING_TOKEN", "")
channel = env.get("ACA_SETTING_CHANNEL", "")
mention = env.get("ACA_SETTING_MENTION", "")
user = env.get("ACA_SETTING_USER") or mention
aca = env["ACA_BIN"]
state = Path(env["ACA_PLUGIN_STATE_DIR"])
records = state / ("threads-" + channel)
# The channel each thread hangs off, by thread id, written when the bot makes it (a record above holds only the thread id;
# for one made before this was kept, Discord is asked once): how a thread under the desk channel is told from one under its
# project's channel
parents = state / ("parents-" + channel)
# Sessions whose thread you opened with /aca chat: posted to even when they're workers and `workers` is off
chats = state / ("chats-" + channel)
# The question message each waiting session's buttons are on
asks = state / ("asks-" + channel)
# When the bot was last connected: the minute timer stands aside while it's fresh
heartbeat = state / ("heartbeat-" + channel)
# What each Discord user's last /aca ls listed, in its order, and when: the session a number given as `session` stands for,
# and the one a number you mention in the main channel stands for while the list is under LIST_FRESH seconds old
lists = state / ("lists-" + channel)
LIST_FRESH = 3600
# A channel for each group with a router (but the desk's, which has the main channel): what you say there goes to that
# router, the group's sessions get their threads under it. Which channel is which group's, as {channel id: {"group": path,
# "router": id}}: the router it had is how a renamed group is told from a new one
projects_on = env.get("ACA_SETTING_PROJECTS", "true") != "false"
projects_file = state / ("projects-" + channel)
# When Discord last refused to make a project channel (no Manage Channels): asked again after ASK_AGAIN seconds
refused_file = state / ("projects-refused-" + channel)
ASK_AGAIN = 600
FRESH = 90
EPHEMERAL = 64
STRING, INTEGER, BOOLEAN, SUBCOMMAND = 3, 4, 5, 1


def tr(zh, en):
    return zh if env.get("ACA_LANG") == "zh" else en


class UnknownChannel(RuntimeError):
    pass


class ArchivedThread(RuntimeError):
    pass


class Unreachable(RuntimeError):
    pass


class Refused(RuntimeError):
    """What to tell you instead of doing it (an aca command said no, a session is missing)."""


class Forbidden(RuntimeError):
    """Discord says the bot lacks a permission for this (Missing Permissions)."""


class UnknownInteraction(RuntimeError):
    """Discord no longer takes an answer to this interaction (10062): it wasn't answered within its 3 seconds."""


class AlreadyAnswered(RuntimeError):
    """This interaction has been answered already (40060)."""


def snowflake(value):
    if not isinstance(value, str) or not re.fullmatch("[0-9]+", value):
        raise ValueError("expected a Discord id (digits only)")
    return value


def session_id(value):
    if not isinstance(value, str) or not re.fullmatch("[a-zA-Z0-9_-]+", value):
        raise ValueError("expected a session id")
    return value


def api(method, path, body=None):
    args = ["curl", "-sS", "--max-time", "20", "-w", "%{stderr}\n%{http_code}",
            "-H", "Authorization: Bot " + token, "-X", method]
    if body is not None:
        args += ["-H", "Content-Type: application/json", "-d", json.dumps(body)]
    result = subprocess.run(args + ["https://discord.com/api/v10/" + path], capture_output=True, text=True)
    status = result.stderr.strip().rsplit("\n", 1)[-1]
    try:
        data = json.loads(result.stdout) if result.stdout.strip() else {}
    except ValueError:
        data = {"message": "unexpected answer"}
    code = data.get("code") if isinstance(data, dict) else None
    # Before the 404s: Discord answers a late interaction callback with 404 too, and that's no channel gone
    if code == 10062:
        raise UnknownInteraction("Unknown interaction (10062)")
    if code == 40060:
        raise AlreadyAnswered("Interaction has already been acknowledged (40060)")
    if status == "404" or code == 10003:
        raise UnknownChannel("unknown Discord channel")
    if code == 50083:
        raise ArchivedThread("thread is archived")
    if code == 50013:
        raise Forbidden(data.get("message") or "Missing Permissions")
    if result.returncode:
        raise Unreachable("Discord can't be reached")
    if (status and not status.startswith("2")) or isinstance(data, dict) and ("message" in data or "code" in data):
        reason = data.get("message") if isinstance(data, dict) else None
        raise RuntimeError(reason or f"Discord HTTP {status}")
    return data


def read(path):
    try:
        return path.read_text().strip()
    except FileNotFoundError:
        return ""


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.{threading.get_ident()}")
    tmp.write_text(value)
    tmp.replace(path)


@contextmanager
def lock(name):
    # flock belongs to the open file, so the bot's threads exclude each other here as other processes do
    locks = state / "locks"
    locks.mkdir(parents=True, exist_ok=True)
    with (locks / name).open("a") as file:
        fcntl.flock(file, fcntl.LOCK_EX)
        yield


def note(text, key=None, every=3600):
    # For the plugin log: the same problem at most once an hour (the bot retries every few seconds), or once in `every`
    # seconds (at most an hour)
    key = key or text
    with lock("notes"):
        try:
            noted = json.loads(read(state / "notes.json") or "{}")
        except ValueError:
            noted = {}
        now = time.time()
        if not isinstance(noted, dict) or not isinstance(noted.get(key, 0), (int, float)):
            noted = {}
        if now - noted.get(key, 0) < every:
            return
        noted = {k: v for k, v in noted.items() if isinstance(v, (int, float)) and now - v < 3600}
        noted[key] = now
        save(state / "notes.json", json.dumps(noted))
    print(f"aca.discord: {text}", flush=True)


def seen(thread):
    return state / ("seen-" + snowflake(thread))


def forget(record, thread):
    record.unlink(missing_ok=True)
    seen(thread).unlink(missing_ok=True)
    (parents / snowflake(thread)).unlink(missing_ok=True)


def made_at(snow):
    # When a Discord id was made, in seconds: the timestamp in its snowflake
    return ((int(snowflake(snow)) >> 22) + 1420070400000) / 1000


def thread_name(title, session):
    return (title if title.strip() else session)[:100]


def create(record, name, parent=None):
    data = api("POST", f"channels/{parent or channel}/threads", {"name": name, "type": 11, "auto_archive_duration": 1440})
    thread = snowflake(data["id"])
    # The new thread's own snowflake marks its creation, even when it has no messages yet.
    save(seen(thread), thread)
    save(parents / thread, parent or channel)
    records.mkdir(exist_ok=True)
    save(record, thread)
    return thread


def parent_known(thread):
    # The channel a thread hangs off: as written down when the bot made it, else asked once and written down ("" once it's
    # gone)
    found = read(parents / snowflake(thread))
    if found:
        return found
    try:
        found = str(api("GET", "channels/" + thread).get("parent_id") or "")
    except UnknownChannel:
        return ""
    if re.fullmatch("[0-9]+", found):
        save(parents / thread, found)
    return found


def rehomed(record, thread, name, row, lay):
    # A session's thread made under another channel than its group's project channel (the desk's, before the group had one)
    # moves there, as Discord can't move a thread: a new one under the project channel from now on, a small line in the old
    # one pointing to it, and the old one archived (kept in Discord, no longer read). Returns the thread to post in
    want = parent_of(row, lay)
    if want == channel or parent_known(thread) in ("", want):
        return thread
    new = create(record, name, want)
    try:
        message(thread, "-# " + tr(f"移到 <#{new}>", f"Moved to <#{new}>"))
        update_thread(thread, {"archived": True})
    except (UnknownChannel, ArchivedThread, Forbidden):
        pass
    seen(thread).unlink(missing_ok=True)
    (parents / thread).unlink(missing_ok=True)
    return new


def message(target, content, ping="", components=None):
    allowed = {"parse": []}
    if ping:
        allowed["users"] = [ping]
    body = {"content": content, "allowed_mentions": allowed}
    if components:
        body["components"] = components
    return api("POST", f"channels/{target}/messages", body)


def update_thread(thread, patch):
    path = "channels/" + thread
    try:
        api("PATCH", path, patch)
    except ArchivedThread:
        if "name" in patch:
            # Discord requires an archived thread to reopen for a name change.
            api("PATCH", path, {**patch, "archived": False})
            api("PATCH", path, {"archived": True})


def thread_of(session):
    return read(records / session_id(session))


# A session not running any more: stopped (by hand or for sitting idle), or its program exited
STOPPED = ("stopped", "exited")


def still_stopped(session):
    # As aca has it now; one it no longer has (removed meanwhile) counts too
    found = run("show", session, "--json")
    if found.returncode:
        return True
    try:
        return json.loads(found.stdout).get("state") in STOPPED
    except ValueError:
        return True


def session_of(thread):
    if not thread:
        return ""
    for record in records.glob("[!.]*"):
        if read(record) == thread:
            return record.name
    return ""


# --- Who is in charge of which channel: the desk of the main one, each project's router of its own ---


def layout():
    # aca's groups as they are now: the routers that count, as aca has it (a router counts only while still registered and in
    # its group), which group is the scratch one (marked by aca; its router is the desk, `aca msg desk`), and the rest that
    # have a router: the projects that get a channel
    groups = json.loads(subprocess.check_output([aca, "group", "ls", "--json"]) or "[]")
    rows = json.loads(subprocess.check_output([aca, "ls", "--json", "--no-screen"]) or "[]")
    where = {r.get("id"): r.get("group", "") for r in rows}
    routers = {g["path"]: g["router"] for g in groups if g.get("path") and g.get("router") and where.get(g["router"]) == g["path"]}
    scratch = next((g["path"] for g in groups if g.get("scratch") is True and g.get("path")), "")
    return {"groups": groups, "routers": routers, "scratch": scratch,
            "projects": {path: r for path, r in routers.items() if path != scratch}}


def is_desk(session, lay):
    return bool(lay["scratch"]) and lay["routers"].get(lay["scratch"]) == session


def load_projects():
    try:
        found = json.loads(read(projects_file) or "{}")
    except ValueError:
        return {}
    if not isinstance(found, dict):
        return {}
    return {k: v for k, v in found.items()
            if re.fullmatch("[0-9]+", k) and isinstance(v, dict) and isinstance(v.get("group"), str)}


def channel_group(where):
    # The group whose project channel this is, "" for any other channel
    return (load_projects().get(where) or {}).get("group", "") if projects_on and where else ""


def channel_name(group):
    # As Discord shows text channel names: lower case, words joined with -; a nested group's levels too (fun/manga: fun-manga)
    name = re.sub(r"[^\w-]", "", re.sub(r"[\s/]+", "-", group.strip().lower()))
    return name.strip("-")[:100] or "project"


def channel_topic(group):
    return tr(f"aca:{group} 的 router", f"aca: router of {group}")[:1024]


def make_channel(group):
    # Next to the desk channel, in its category, private as it is: its permission overwrites are copied
    desk = api("GET", "channels/" + channel)
    body = {"name": channel_name(group), "type": 0, "topic": channel_topic(group),
            "permission_overwrites": [{k: o[k] for k in ("id", "type", "allow", "deny") if k in o}
                                      for o in desk.get("permission_overwrites") or [] if isinstance(o, dict)]}
    if desk.get("parent_id"):
        body["parent_id"] = desk["parent_id"]
    made = snowflake(api("POST", f"guilds/{guild(desk)}/channels", body)["id"])
    # Its own id marks its start, as a thread's does: what is said there from now on is taken in
    save(seen(made), made)
    return made


def refused_lately():
    at = read(refused_file)
    return at.isdigit() and time.time() - int(at) < ASK_AGAIN


def project_channels(lay):
    # The project channels as {group: channel id}, after making them match aca: a channel made for each project that has
    # none, renamed with its group (the same router, a group path that's gone), forgotten (left in Discord) once its group is
    # gone. Without Manage Channels none is made: said in the log once an hour, asked again in 10 minutes; their sessions'
    # threads stay under the desk channel meanwhile
    if not projects_on:
        return {}
    paths = {g.get("path") for g in lay["groups"]}
    with lock("projects-" + channel):
        known = load_projects()
        before = json.dumps(known, sort_keys=True)
        for group, router in lay["projects"].items():
            mine = next((k for k, v in known.items() if v["group"] == group), None)
            if mine:
                known[mine]["router"] = router
                continue
            moved = next((k for k, v in known.items() if v["group"] not in paths and v.get("router") == router), None)
            if moved:
                try:
                    api("PATCH", "channels/" + moved, {"name": channel_name(group), "topic": channel_topic(group)})
                    known[moved]["group"] = group
                    continue
                except Forbidden:
                    # Not allowed to rename it: still that project's channel, under its old name
                    known[moved]["group"] = group
                    note(tr("无法给项目频道改名:请给 bot「管理频道」权限", "Can't rename a project channel: give the bot Manage Channels"),
                         key="projects-rename")
                    continue
                except UnknownChannel:
                    del known[moved]
            if refused_lately():
                continue
            try:
                known[make_channel(group)] = {"group": group, "router": router}
            except Forbidden:
                save(refused_file, str(int(time.time())))
                note(tr("无法建项目频道:请给 bot「管理频道」权限", "Can't make project channels: give the bot Manage Channels"),
                     key="projects-refused")
        for k in [k for k, v in known.items() if v["group"] not in paths]:
            del known[k]
        if json.dumps(known, sort_keys=True) != before:
            save(projects_file, json.dumps(known, ensure_ascii=False))
    return {v["group"]: k for k, v in known.items()}


def drop_project(where):
    # A project channel someone deleted: forgotten, made again when next needed
    with lock("projects-" + channel):
        known = load_projects()
        if known.pop(where, None) is not None:
            save(projects_file, json.dumps(known, ensure_ascii=False))
    seen(where).unlink(missing_ok=True)


def home_of(row, lay):
    # The channel a session is in charge of, where its turns go: the desk's is the main channel, a project router's its
    # project's channel; "" for any other session (it has a thread), or when project channels are off or it couldn't be made
    if not projects_on:
        return ""
    if is_desk(row["id"], lay):
        return channel
    group = row.get("group", "")
    if lay["projects"].get(group) == row["id"]:
        return project_channels(lay).get(group, "")
    return ""


def parent_of(row, lay):
    # Where a session's new thread goes: under its group's project channel, the desk channel when that has none
    return project_channels(lay).get(row.get("group", ""), "") or channel


def place_of(row, lay):
    # Where a session's messages are: the channel it's in charge of, or its thread ("" before it has one)
    return home_of(row, lay) or thread_of(row["id"])


def home_known(row, lay):
    # home_of() from what's written down alone: no channel made or renamed, no lock another process may hold while it
    # talks to Discord. What an interaction is answered with goes by this (Discord waits 3 seconds for it)
    if not projects_on:
        return ""
    if is_desk(row["id"], lay):
        return channel
    group = row.get("group", "")
    if lay["projects"].get(group) == row["id"]:
        return next((k for k, v in load_projects().items() if v["group"] == group), "")
    return ""


def place_known(row, lay):
    return home_known(row, lay) or thread_of(row["id"])


# The question a waiting session's buttons answer: what agent.waiting said, compared with what `aca show` says when one is
# pressed. Both come from the same record aca keeps.
def fingerprint(ask, kind, options):
    text = json.dumps([ask or "", kind or "", list(options or [])], ensure_ascii=False)
    return hashlib.sha256(text.encode()).hexdigest()[:12]


def button(custom_id, label, style=2):
    return {"type": 2, "style": style, "label": label[:80], "custom_id": custom_id}


def action_rows(items):
    return [{"type": 1, "components": items[i:i + 5]} for i in range(0, len(items), 5)]


def ask_buttons(session, data, row):
    # Only for what `aca answer` can press: a permission box, or one question with a single choice (numbers 1 to 9)
    kind, options = data.get("kind") or "", data.get("options") or []
    base = f"aca:ans:{session}:{fingerprint(data.get('ask'), kind, options)}"
    look = button(f"aca:scr:{session}", tr("看屏幕", "Screen"))
    if len(base) > 90:
        return None
    if kind == "permission":
        return action_rows([button(base + ":yes", tr("允许", "Allow"), 3), button(base + ":no", tr("拒绝", "Deny"), 4), look])
    if kind != "choice" or not options or (row.get("run") or {}).get("ask_multi"):
        return None
    picks = [(str(i), f"{i} {o}") for i, o in enumerate(options[:9], 1)]
    if len(picks) <= 5:
        return action_rows([button(f"{base}:{n}", label, 1) for n, label in picks]) + action_rows([look])
    menu = {"type": 3, "custom_id": base, "placeholder": tr("选择", "Choose"),
            "options": [{"label": label[:100], "value": n} for n, label in picks]}
    return [{"type": 1, "components": [menu]}] + action_rows([look])


def load_ask(session):
    try:
        rec = json.loads(read(asks / session) or "{}")
    except ValueError:
        return {}
    return rec if isinstance(rec, dict) and rec.get("message") and rec.get("channel") else {}


def drop_buttons(where, msg, content=None):
    body = {"components": []}
    if content is not None:
        body.update(content=content, allowed_mentions={"parse": []})
    try:
        api("PATCH", f"channels/{snowflake(where)}/messages/{snowflake(msg)}", body)
    except (RuntimeError, ValueError):
        # Gone, or in a thread that has since closed: nothing left to press there anyway
        pass


def with_line(content, line):
    return content[:2000 - len(line) - 1] + "\n" + line if content else line


def answer_word(kind, said):
    if kind == "permission" and said in ("yes", "no"):
        return tr("允许", "allowed") if said == "yes" else tr("拒绝", "denied")
    if said == ESC:
        return tr("关掉提问", "closed the question")
    return said


def unbutton(session):
    rec = load_ask(session)
    if rec:
        (asks / session).unlink(missing_ok=True)
        drop_buttons(rec["channel"], rec["message"])


def answered(session, data):
    # Answered in aca (the list's s, aca answer): the question's buttons go, and it says who answered what
    rec = load_ask(session)
    if not rec:
        return
    (asks / session).unlink(missing_ok=True)
    by = data.get("by") or ""
    who = tr("你", "you") if by == "you" else tr(f"会话 {by}", f"session {by}")
    said = answer_word(rec.get("kind"), data.get("answer") or "")
    drop_buttons(rec["channel"], rec["message"], with_line(rec.get("content") or "", "✓ " + tr(f"{who}已回答:{said}", f"Answered by {who}: {said}")))


# --- What a session says, in the markdown Discord shows: its replies, questions and errors, and the quotes of them ---

# A line opening or closing a code block (``` or ~~~, three or more), as CommonMark has it
FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")
# A table's delimiter row (|---|:---:|), a thematic break (---, ***, ___), a heading Discord doesn't show (#### and deeper),
# a task list item (- [ ] / - [x]), an HTML line break
DELIMITER = re.compile(r"^\s*\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*)*\|?\s*$")
RULE = re.compile(r"^ {0,3}([-*_])(?:[ \t]*\1){2,}[ \t]*$")
DEEP = re.compile(r"^ {0,3}#{4,6}(?:[ \t]+(.*?))?(?:[ \t]+#+)?[ \t]*$")
TASK = re.compile(r"^(\s*(?:[-*+]|[0-9]+[.)])[ \t]+)\[([ xX])\](?=\s|$)")
BREAK = re.compile(r"<br\s*/?>", re.IGNORECASE)
# What Discord reads as a block only at the start of a line: a heading, small text, a list item, a quote, a code block
BLOCK = re.compile(r"(?:#{1,3}[ \t]|-#[ \t]|[-*+][ \t]|[0-9]+[.)][ \t]|>>>[ \t]|>[ \t]|```|~~~)")
# Discord's limit on a message, and how much of one reply is posted (two messages' worth, as before)
MESSAGE = 2000
REPLY = 4000


def opens(line):
    # The fence a line opens a code block with, and what follows it (its language): "```py"; "" for any other line
    m = FENCE.match(line)
    if not m or m.group(1)[0] == "`" and "`" in m.group(2):
        return ""
    return line.strip()


def marker(opener):
    # The fence that closes the code block opener opened
    return re.match(r"`+|~+", opener).group()


def closes(opener, line):
    m = FENCE.match(line)
    mark = marker(opener)
    return bool(m) and m.group(1)[0] == mark[0] and len(m.group(1)) >= len(mark) and not m.group(2).strip()


def open_fences(lines):
    # For each line: the opening line of the code block still open after it, "" outside one
    found, opener = [], ""
    for line in lines:
        if opener:
            if closes(opener, line):
                opener = ""
        else:
            opener = opens(line)
        found.append(opener)
    return found


def outside_code(line, change):
    # change() applied to what's outside the line's inline code (`…`)
    out, at = [], 0
    for m in re.finditer(r"(`+).+?\1", line):
        out += [change(line[at:m.start()]), m.group()]
        at = m.end()
    return "".join(out + [change(line[at:])])


def table_cells(line):
    s = line.strip()
    if s.startswith("|"):
        s = s[1:]
    if s.endswith("|") and not s.endswith("\\|"):
        s = s[:-1]
    return [c.strip().replace("\\|", "|") for c in re.split(r"(?<!\\)\|", s)]


def starts_table(line, below):
    # A table's header row: its delimiter row right below, with as many cells (GitHub's rule)
    return ("|" in line and "|" in below and bool(DELIMITER.match(below))
            and len(table_cells(line)) == len(table_cells(below)))


def table_item(header, row):
    # A table row as a list item: its first cell in bold, then the others; with three columns or more each after its
    # column's name (- **A** · B: b · C: c), with two only the other one (- **A**: b). Every cell's words stay. A first cell
    # with bold of its own (**K2** (`Qwen3-4B`)) is left as it is: wrapped again it would read ****K2**…**
    two = max(len(header), len(row)) <= 2
    first = row[0] if row else ""
    rest = []
    for i, cell in enumerate(row[1:], 1):
        if cell:
            name = header[i] if not two and i < len(header) else ""
            rest.append(f"{name}: {cell}" if name else cell)
    lead = first if "**" in first else f"**{first}**" if first else ""
    if two:
        text = ": ".join(t for t in (lead, rest[0] if rest else "") if t)
    else:
        text = " · ".join(t for t in [lead] + rest if t)
    # A break inside a cell: the item goes on, indented, on the next line
    return BREAK.sub("\n  ", "- " + text) if text else ""


def folded(lines):
    # Outside code blocks: blank lines in a row as one, none at the start or the end (Discord shows each of them as a
    # blank line). Inside: as they are
    out, opener = [], ""
    for line in lines:
        if opener:
            out.append(line)
            if closes(opener, line):
                opener = ""
        elif not line.strip():
            if out and out[-1]:
                out.append("")
        else:
            opener = opens(line)
            out.append(line)
    while not opener and out and not out[-1]:
        out.pop()
    return out


def discord_md(text):
    # A session's markdown as Discord shows it, what's inside code blocks left as it is: a table becomes a list (an item a
    # row), a heading deeper than ### a bold line, thematic breaks go, task boxes become ☐ / ☑, <br> a line break; blank
    # lines folded (see folded())
    lines = text.replace("\r\n", "\n").split("\n")
    out, opener, i = [], "", 0
    while i < len(lines):
        line = lines[i]
        i += 1
        if opener:
            out.append(line)
            if closes(opener, line):
                opener = ""
            continue
        opener = opens(line)
        if opener:
            out.append(line)
            continue
        if i < len(lines) and starts_table(line, lines[i]):
            header, rows = table_cells(line), []
            i += 1
            while i < len(lines) and lines[i].strip() and "|" in lines[i] and not opens(lines[i]):
                rows.append(table_cells(lines[i]))
                i += 1
            # Only a header: its words as one item
            items = [table_item(header, r) for r in rows] if rows else [table_item([], header)]
            out += [item for item in items if item]
            continue
        if RULE.match(line):
            out.append("")
            continue
        deep = DEEP.match(line)
        if deep:
            line = f"**{deep.group(1)}**" if deep.group(1) else ""
        line = TASK.sub(lambda m: m.group(1) + ("☐" if m.group(2) == " " else "☑"), line)
        out.append(outside_code(line, lambda s: BREAK.sub("\n", s)))
    # Joined and cut again: a <br> or a table cell's break put line breaks inside an item
    return "\n".join(folded("\n".join(out).split("\n")))


def marked(prefix, body):
    # The status mark (and its @) before a reply: on a line of its own when the reply starts with what Discord reads as a
    # block only at the start of a line (a heading, a list, a quote, a code block), so that still shows as one
    if not prefix:
        return body
    body = body.lstrip("\n")
    if BLOCK.match(body.lstrip(" \t")):
        return prefix.rstrip() + "\n" + body
    return prefix + body


def split_message(text, limit=MESSAGE):
    # Messages of at most limit characters each: cut at a blank line, else at a line break, else inside a line; not inside
    # a code block while there's another place in the second half, and when it has to be, the block is closed at the end
    # of one part and opened again (with its language) at the start of the next. A code block left open at the end is
    # closed. The first cut each time is the latest one in the first of these that has any: blank line, line break, line
    # break inside a code block, in the second half; the same anywhere; inside the line
    lines = text.split("\n")
    fences = open_fences(lines)
    if fences and fences[-1]:
        lines.append(marker(fences[-1]))
        fences.append("")
        text = "\n".join(lines)
    # Each line break: where it is, the code block open after it, whether a blank line follows; where each line starts
    breaks, starts, at = [], [], 0
    for k, line in enumerate(lines):
        starts.append(at)
        at += len(line)
        if k + 1 < len(lines):
            breaks.append((at, fences[k], not lines[k + 1].strip()))
            at += 1
    parts, start, head = [], 0, ""
    while len(head) + len(text) - start > limit:
        room = limit - len(head)
        fits = [b for b in breaks if start < b[0] and b[0] - start + (len(marker(b[1])) + 1 if b[1] else 0) <= room]
        half = start + room // 2
        tiers = (lambda p, o, blank: p >= half and not o and blank, lambda p, o, blank: p >= half and not o,
                 lambda p, o, blank: p >= half, lambda p, o, blank: not o and blank, lambda p, o, blank: not o,
                 lambda p, o, blank: True)
        cut = next((max(b for b in fits if tier(*b)) for tier in tiers if any(tier(*b) for b in fits)), None)
        if cut:
            end, opener, _ = cut
            after = end + 1
        else:
            # A line longer than a message: cut inside it, inside the code block it's in, if any
            k = max(i for i, s in enumerate(starts) if s <= start + room)
            opener = fences[k - 1] if k else ""
            end = start + room - (len(marker(opener)) + 1 if opener else 0)
            after = end
        parts.append(head + text[start:end] + ("\n" + marker(opener) if opener else ""))
        start, head = after, (opener + "\n" if opener else "")
        if not opener:
            while start < len(text) and text[start] == "\n":
                start += 1
    parts.append(head + text[start:])
    return [p for p in parts if p.strip()]


def clip(text, room):
    # At most room characters, ending in … when cut; a code block left open by the cut closed within them
    if len(text) <= room:
        return text
    cut = text[:max(room - 1, 0)] + "…"
    opener = open_fences(cut.split("\n"))[-1]
    if not opener:
        return cut
    closer = "\n" + marker(opener)
    cut = text[:max(room - 1 - len(closer), 0)] + "…"
    opener = open_fences(cut.split("\n"))[-1]
    return cut + ("\n" + marker(opener) if opener else "")


def quoted(text, room):
    # A reply quoted line by line (> ), as Discord shows it, in at most room characters
    shown, size = "", room
    while size > 1:
        shown = "\n".join("> " + line for line in clip(text, size).split("\n"))
        if len(shown) <= room:
            return shown
        size -= len(shown) - room
    return ""


def post():
    if sys.argv[2:] == ["test"]:
        message(channel, "**aca**\nDiscord works")
        print("posted")
        return
    event = env["ACA_PLUGIN_EVENT"]
    data = json.loads(env["ACA_PLUGIN_EVENT_JSON"])
    session = session_id(env["ACA_SESSION_ID"])
    record = records / session
    with lock("session-" + session):
        if event == "ask.answered":
            answered(session, data)
            return
        thread = read(record)
        if event.startswith("session."):
            if event == "session.removed":
                (chats / session).unlink(missing_ok=True)
                (asks / session).unlink(missing_ok=True)
            if not thread:
                return
            if event == "session.stopped" and not still_stopped(session):
                # Up again before this got its turn (a router's next shift, a start right after): its thread stays open
                return
            # Stopped, archived, removed: archived only, the record kept (but for a removed one); a new message reopens it
            patch = ({"name": thread_name(data["title"], session)} if event in ("session.renamed", "session.titled")
                     else {"archived": True})
            try:
                update_thread(thread, patch)
            except UnknownChannel:
                forget(record, thread)
                return
            if event == "session.removed":
                forget(record, thread)
            return

        # A question still showing buttons is over once the turn ends or another question comes
        unbutton(session)
        row = subprocess.run([aca, "show", session, "--json"], capture_output=True, text=True)
        if row.returncode:
            return
        row = json.loads(row.stdout)
        reply = data.get("via") == "Discord"
        workers = env.get("ACA_SETTING_WORKERS") == "true" or (chats / session).exists()
        if not reply and (row.get("attached") or row.get("parent") and not workers):
            return
        lay = layout()
        # The desk and each project's router post in the channel they're in charge of, every turn; with project channels
        # off, the desk only what you said from Discord, in its main channel (its other turns go to its thread)
        home = home_of(row, lay) or (channel if reply and is_desk(session, lay) else "")
        field, mark = {"turn.done": ("last", "✓"), "agent.waiting": ("ask", "?"), "turn.failed": ("error", "✕")}[event]
        ping = mention if event == "agent.waiting" else ""
        prefix = "" if home and reply else mark + " "
        if ping:
            prefix += f"<@{ping}> "
        text = marked(prefix, discord_md(data.get(field) or "")[:REPLY])
        if not text:
            return
        buttons = ask_buttons(session, data, row) if event == "agent.waiting" else None
        name = thread_name(row["title"], session)
        if not home and thread:
            thread = rehomed(record, thread, name, row, lay)
        target = home or thread or create(record, name, parent_of(row, lay))
        # If the thread or project channel disappears between parts, repeat the whole reply in its replacement.
        for attempt in range(2):
            try:
                parts = split_message(text)
                for n, part in enumerate(parts):
                    last = n == len(parts) - 1
                    sent = message(target, part, ping if n == 0 else "", buttons if last else None)
                if buttons and isinstance(sent, dict) and sent.get("id"):
                    kept = {"channel": target, "message": sent["id"], "content": parts[-1],
                            "kind": data.get("kind") or "", "options": data.get("options") or []}
                    save(asks / session, json.dumps(kept, ensure_ascii=False))
                return
            except UnknownChannel:
                if target == channel or attempt:
                    raise
                if home:
                    drop_project(home)
                    home = home_of(row, lay)
                    target = home or thread or create(record, name, parent_of(row, lay))
                else:
                    forget(record, target)
                    target = create(record, name, parent_of(row, lay))


def guild(desk=None):
    # desk: the desk channel as Discord just described it, when that's at hand
    cache = state / ("guild-" + channel)
    found = read(cache)
    if not found:
        found = snowflake((desk or api("GET", "channels/" + channel))["guild_id"])
        save(cache, found)
    return found


def active_threads():
    return api("GET", f"guilds/{guild()}/threads/active")["threads"]


@functools.lru_cache(maxsize=None)
def bot_self():
    # Who the bot is: its user id, and the roles Discord manages for it in this server (picking the bot from the @ list can
    # insert its role's mention instead). Asked once per token and kept in the state directory, not every minute.
    cache = state / ("self-" + channel)
    key = hashlib.sha256(token.encode()).hexdigest()[:16]
    try:
        known = json.loads(read(cache) or "{}")
    except ValueError:
        known = {}
    if isinstance(known, dict) and known.get("key") == key and isinstance(known.get("roles"), list) and known.get("bot"):
        return known["bot"], known["roles"]
    bot = snowflake(api("GET", "users/@me")["id"])
    try:
        roles = api("GET", f"guilds/{guild()}/roles")
    except Unreachable:
        raise
    except RuntimeError:
        # Not allowed to list the roles, or Discord failed this time: go by the bot's own mention for this run, ask again
        # on the next.
        return bot, []
    mine = [r["id"] for r in roles if isinstance(r, dict) and (r.get("tags") or {}).get("bot_id") == bot]
    save(cache, json.dumps({"key": key, "bot": bot, "roles": mine}))
    return bot, mine


mention_at_start = re.compile(r"\s*<@([!&]?)([0-9]+)>\s*")


def unaddressed(words):
    # Mentions of the bot in front are how you call it in the channel, not part of what you said; anyone else's stay.
    if not mention_at_start.match(words):
        return words
    bot, roles = bot_self()
    while True:
        found = mention_at_start.match(words)
        if not found:
            return words
        kind, target = found.groups()
        if not (target in roles if kind == "&" else target == bot):
            return words
        words = words[found.end():]


def messages(target, query):
    result = api("GET", f"channels/{target}/messages?{query}")
    if not isinstance(result, list):
        raise ValueError("expected a list of messages")
    return result


def venv_dir():
    return state / "venv"


def venv_python():
    return venv_dir() / "bin" / "python"


def in_venv(code):
    # What the venv's python prints for this code, "" when there's no venv or it fails
    py = venv_python()
    if not py.exists():
        return ""
    try:
        found = subprocess.run([str(py), "-B", "-c", code], capture_output=True, text=True, stdin=subprocess.DEVNULL)
    except OSError:
        return ""
    return found.stdout.strip() if found.returncode == 0 else ""


def installed():
    # The discord.py version in the plugin's venv, "" when there's none
    return in_venv("import discord; print(discord.__version__)")


def venv_version():
    return in_venv("import sys; print('.'.join(str(n) for n in sys.version_info[:3]))")


def venv_record():
    # Which Python the venv was made with, as bot.py wrote it down
    try:
        found = json.loads(read(state / "venv-python") or "{}")
    except ValueError:
        return {}
    return found if isinstance(found, dict) else {}


def pythons():
    # What bot.py makes the venv with, in order, each with whether only prebuilt wheels are taken: the python setting
    # alone (yours to choose, so building is allowed); otherwise python3 from PATH, then the system's.
    # ACA_DISCORD_SYSTEM_PYTHON stands in for /usr/bin/python3 in tests only
    chosen = env.get("ACA_SETTING_PYTHON", "").strip()
    if chosen:
        return [(os.path.expanduser(chosen), False)]
    found = []
    for py in (shutil.which("python3"), env.get("ACA_DISCORD_SYSTEM_PYTHON") or SYSTEM_PYTHON):
        if py and os.path.exists(py) and not stand_in(py) and all(os.path.realpath(py) != os.path.realpath(p) for p, _ in found):
            found.append((py, True))
    return found


def stand_in(py):
    # On a Mac without the Command Line Tools, /usr/bin/python3 only offers to install them (a dialog each time it runs)
    if sys.platform != "darwin" or os.path.realpath(py) != SYSTEM_PYTHON:
        return False
    try:
        return subprocess.run(["/usr/bin/xcode-select", "-p"], capture_output=True, stdin=subprocess.DEVNULL).returncode != 0
    except OSError:
        return False


def beat():
    save(heartbeat, str(int(time.time())))


def beat_age():
    last = read(heartbeat)
    return int(time.time()) - int(last) if last.isdigit() else None


def check():
    have = installed()
    if have == DISCORD_PY:
        print(f"discord.py: {have} in {venv_dir()}")
    else:
        print(f"discord.py: {have or 'not installed'} (the bot installs {DISCORD_PY} into {venv_dir()} when it starts)")
    if have:
        print(f"venv python: {venv_record().get('python') or 'unknown'} ({venv_version() or '?'})")
    else:
        tries = " then ".join(py for py, _ in pythons())
        print("venv python: none yet " + (f"(the bot tries {tries})" if tries else "(no python3 found to make it with)"))
    age = beat_age()
    print("bot online: " + (f"yes (heartbeat {age}s ago)" if age is not None and age < FRESH else "no"))
    latest = messages(channel, "limit=5")
    print("reads the channel: yes")
    mine = [m for m in latest if m["author"]["id"] == user]
    if not mine:
        print("your messages: none among the latest 5 (say something there, then check again)")
    elif any(m.get("content") for m in mine):
        print("sees what you wrote: yes")
    else:
        print("sees what you wrote: no (turn on Message Content Intent for the bot)")
    try:
        active_threads()
    except (KeyError, TypeError, ValueError, RuntimeError) as err:
        raise RuntimeError(f"reads active threads: no ({err})") from err
    print("reads active threads: yes")
    if projects_on:
        mine = project_channels(layout())
        if refused_lately():
            print("makes project channels: no (give the bot Manage Channels)")
        print("project channels: " + (", ".join(f"{group} ({where})" for group, where in sorted(mine.items())) or "none"))


# --- Typing where a session's messages are, while it waits for your answer, answers it ---

# The answer to `aca answer` that closes the question (Esc) instead of picking an option: a permission box is denied
ESC = "esc"
# A permission box answered in words: the whole message, without the punctuation around it
YES = ("y", "yes", "允许", "可以", "同意", "ok", "好")
NO = ("n", "no", "拒绝", "不行", "不要")
# An option's number at the start of what you said: digits with no ASCII letter or digit right after them (1可以, 2, 然后…,
# 3. 好; not 12点 with fewer options, not v2), and not joined to more digits by . : / - (1.5, 10:30)
LEADING = re.compile(r"\s*([1-9][0-9]{0,3})(?![A-Za-z0-9])(?![.:/-][0-9])")


def trimmed(words):
    # Without the spaces, punctuation and symbols around it
    edge = lambda c: c.isspace() or unicodedata.category(c)[0] in "PSZ"
    i, j = 0, len(words)
    while i < j and edge(words[i]):
        i += 1
    while j > i and edge(words[j - 1]):
        j -= 1
    return words[i:j]


def typed_answer(words, asking):
    # What these words answer the question asking describes (aca show's run: ask_kind, ask_opts, ask_multi), as (the answer
    # for aca answer, whether the words go to the session after it), None when typing doesn't answer that kind. A single
    # choice: the number they start with, while it's one of its options; the words go after the answer unless that number
    # is all they say. Several questions at once, multiple choice, or words that don't start with an option's number: the
    # question is closed and the words go after. A permission box: yes or no when that's all they say, otherwise denied and
    # the words go after (how to do it instead)
    kind, opts = asking.get("ask_kind") or "", asking.get("ask_opts") or []
    if kind == "permission":
        said = trimmed(words).lower()
        return ("yes", False) if said in YES else ("no", False) if said in NO else ("no", True)
    if kind != "choice":
        return None
    number = LEADING.match(words)
    if not asking.get("ask_multi") and number and int(number.group(1)) <= min(len(opts), 9):
        return number.group(1), bool(trimmed(words[number.end():]))
    return ESC, True


def typed_line(word, asking):
    # What the question's message says once you typed its answer
    if word == ESC:
        return "✓ " + tr("你在这里回了话,提问已关掉", "You replied here; the question was closed")
    opts = asking.get("ask_opts") or []
    if asking.get("ask_kind") == "permission":
        shown = answer_word("permission", word)
    else:
        shown = f"{word} {opts[int(word) - 1]}" if int(word) <= len(opts) else word
    return "✓ " + tr(f"你在这里回答了:{shown}", f"You answered here: {shown}")


def answer_typed(where, session, words, held):
    # When the session asks you something, what you said in where answers it (see typed_answer()), before it's handed on:
    # the question's message then says so, its buttons gone. "" when it isn't asking: your words go as they are; "ask"
    # while it asks what typing doesn't answer; "send" when the words still go to it (after the answer, or because aca
    # couldn't answer: why is said in where); "done" when they don't. held: the session's lock is held already
    found = run("show", session, "--json")
    if found.returncode:
        return ""
    row = json.loads(found.stdout)
    if row.get("state") != "ask":
        return ""
    asking = row.get("run") or {}
    picked = typed_answer(words, asking)
    if not picked:
        return "ask"
    word, more = picked
    sid = session_id(row["id"])
    with nullcontext() if held else lock("session-" + sid):
        rec = load_ask(sid)
        if rec:
            # Answered from here: the ask.answered event leaves this message to the line below
            (asks / sid).unlink(missing_ok=True)
        out = run("answer", sid, word)
        if out.returncode:
            if rec:
                save(asks / sid, json.dumps(rec, ensure_ascii=False))
            message(where, "✕ " + said(out))
            return "send"
        line = typed_line(word, asking)
        if rec:
            drop_buttons(rec["channel"], rec["message"], with_line(rec.get("content") or "", line))
        else:
            message(where, line)
    return "send" if more else "done"


def desk_id():
    # The desk's session id, "" without one
    lay = layout()
    return lay["routers"].get(lay["scratch"], "") if lay["scratch"] else ""


def receive(target, session, last, project=False):
    # What you said in a channel or thread since last: to the desk (session "desk"), a project channel's router (project; ""
    # when that project has no router now) or the thread's session. While that one asks you something, what you said
    # answers it first (see answer_typed())
    cursor = seen(target)
    if not last:
        latest = messages(target, "limit=1")
        save(cursor, snowflake(latest[0]["id"]) if latest else "0")
        return
    batch = messages(target, f"after={last}&limit=100")
    no_desk = False
    for msg in sorted(batch, key=lambda m: int(snowflake(m["id"]))):
        author, words = msg["author"], msg.get("content", "")
        if author["id"] == user and not author.get("bot") and not no_desk:
            words = unaddressed(words)
        else:
            words = ""
        # Nothing left once the mention is taken off: nothing to hand on.
        if words.strip() and project and not session:
            message(target, tr("这个项目现在没有 router,这句话没有交出去", "This project has no router now; that wasn't handed on."))
        elif words.strip():
            asked = desk_id() if session == "desk" else session
            answered = answer_typed(target, asked, words, held=session != "desk" and not project) if asked else ""
            if answered == "done":
                save(cursor, msg["id"])
                continue
            # The desk and project routers can't see your /aca ls: the numbers in it are named for them, unless it's asking
            # you something (a number then is the answer)
            if not answered and (session == "desk" or project):
                words = naming_numbers(words)
            sent = subprocess.run([aca, "msg", session, "--via", "Discord"], input=words, text=True, capture_output=True)
            if session == "desk" and sent.returncode == 3:
                no_desk = True
            elif sent.returncode:
                error = sent.stderr.strip()
                if session != "desk" and not project and error in (f"no session {session}", f"没有会话 {session}"):
                    message(target, tr("这个会话已经不在了", "This session no longer exists."))
                    forget(records / session, target)
                    (chats / session).unlink(missing_ok=True)
                    return
                raise RuntimeError(error or "a message wasn't taken in, trying again next time")
        save(cursor, msg["id"])


def receive_project(where, group, lay):
    with lock("pull-" + where):
        receive(where, lay["projects"].get(group, ""), read(seen(where)), project=True)


def pull():
    with lock("pull-" + channel):
        receive(channel, "desk", read(seen(channel)))
        lay = layout() if projects_on else None
        mine = project_channels(lay) if lay else {}
        if mine:
            # Only the project channels with something new since they were last read
            latest = {c.get("id"): int(c.get("last_message_id") or 0) for c in api("GET", f"guilds/{guild()}/channels")
                      if isinstance(c, dict)}
            for group, where in mine.items():
                if where in latest and latest[where] > int(read(seen(where)) or 0):
                    try:
                        receive_project(where, group, lay)
                    except UnknownChannel:
                        continue
        mappings = list(records.glob("[!.]*"))
        if not mappings:
            return
        parents = {channel} | set(mine.values())
        latest = {t["id"]: int(t.get("last_message_id") or 0) for t in active_threads() if t.get("parent_id", channel) in parents}
        for record in mappings:
            with lock("session-" + record.name):
                thread = read(record)
                if thread in latest:
                    last = read(seen(thread))
                    if latest[thread] > int(last or 0):
                        try:
                            receive(thread, record.name, last)
                        except UnknownChannel:
                            # A deletion after the listing: the next outgoing event replaces this thread.
                            continue


# --- The bot's side: what the gateway sends (bot.py), handled with the same REST calls as the timer and the hooks ---


def handle(payload):
    if not isinstance(payload, dict):
        return
    if "event" in payload:
        return aca_event(payload)
    if payload.get("tick") == "typing":
        return typing_tick()
    if payload.get("tick") == "tidy":
        return tidy_tick()
    if payload.get("op") != 0:
        return
    kind, data = payload.get("t"), payload.get("d") or {}
    if kind in ("READY", "RESUMED"):
        connected(data, kind == "READY")
    elif kind == "MESSAGE_CREATE":
        arrived(data)
    elif kind == "INTERACTION_CREATE":
        interaction(data)


def connected(data, fresh):
    # Connected, or back after a break: take in what was said meanwhile, as the timer would have
    beat()
    trouble = None
    app = (data.get("application") or {}).get("id")
    if fresh and app:
        try:
            register(snowflake(app))
        except (RuntimeError, ValueError, KeyError, TypeError) as err:
            trouble = err
    pull()
    if trouble:
        raise RuntimeError(f"/aca isn't registered: {trouble}")


def arrived(msg):
    # Your new message in the channel or a known thread: take it in now, from the same read position as the timer
    author = msg.get("author") or {}
    if author.get("id") != user or author.get("bot"):
        return
    where = msg.get("channel_id")
    if where == channel:
        with lock("pull-" + channel):
            receive(channel, "desk", read(seen(channel)))
        return
    group = channel_group(where)
    if group:
        receive_project(where, group, layout())
        return
    session = session_of(where)
    if session:
        with lock("session-" + session):
            if thread_of(session) == where:
                receive(where, session, read(seen(where)))


# Typing while a session with a thread runs a turn: from turn.started until it ends or waits for you
typing_now = {}
typing_lock = threading.Lock()
TYPING_ENDS = ("turn.done", "turn.failed", "turn.interrupted", "agent.waiting", "agent.exited", "session.stopped",
               "session.archived", "session.removed")


def aca_event(ev):
    name, session = ev.get("event"), ev.get("session")
    if not isinstance(session, str) or not re.fullmatch("[a-zA-Z0-9_-]+", session):
        return
    if name == "turn.started":
        thread = typing_place(session)
        if thread:
            with typing_lock:
                typing_now[session] = thread
            typing(session, thread)
    elif name in TYPING_ENDS:
        with typing_lock:
            typing_now.pop(session, None)


def typing_place(session):
    # Where a session's typing shows: the channel it's in charge of (the desk, a project router), else its thread. Only a
    # router is looked up further
    if projects_on:
        lay = layout()
        if session in lay["routers"].values():
            found = run("show", session, "--json")
            if found.returncode == 0:
                return place_of(json.loads(found.stdout), lay)
    return thread_of(session)


def projects_tick():
    # The bot's minute: project channels for new routers, renamed groups
    if projects_on:
        project_channels(layout())


def tidy_tick():
    # The bot's 10 minutes: the threads due get archived, as /aca tidy does (see tidy()); never deleted
    tidy()


def typing_tick():
    with typing_lock:
        now = list(typing_now.items())
    for session, thread in now:
        typing(session, thread)


def typing(session, thread):
    try:
        api("POST", f"channels/{thread}/typing", {})
    except (UnknownChannel, ArchivedThread):
        with typing_lock:
            if typing_now.get(session) == thread:
                del typing_now[session]


# /aca: one command, its subcommands below. Descriptions in English, Chinese for a Chinese Discord
# The Chinese descriptions in traditional characters, for a Discord set to 繁體中文 (zh-TW); the names stay as they are
TRADITIONAL = {
    "aca 会话": "aca 會話",
    "会话(/aca ls 的编号、标题或 id);在会话的串里默认是它": "會話(/aca ls 的編號、標題或 id);在會話的串裡默認是它",
    "会话列表:状态、标题、id、空闲时长": "會話列表:狀態、標題、id、空閒時長",
    "显示哪些:活跃(默认)、空闲、已停止、最近 24 小时、全部": "顯示哪些:活躍(默認)、空閒、已停止、最近 24 小時、全部",
    "活跃": "活躍",
    "空闲": "空閒",
    "已停止": "已停止",
    "最近 24 小时": "最近 24 小時",
    "全部": "全部",
    "只看这个分组": "只看這個分組",
    "打开会话的串": "打開會話的串",
    "新建会话并对它说这句话": "新建會話並對它說這句話",
    "对它说的话": "對它說的話",
    "工具[:账号];默认:new_tool 设置,否则同总台": "工具[:帳號];默認:new_tool 設置,否則同總台",
    "分组;默认:不属于项目的那组": "分組;默認:不屬於項目的那組",
    "状态、目录、账号、最后一条回复": "狀態、目錄、帳號、最後一條回覆",
    "屏幕的最后几行": "屏幕的最後幾行",
    "行数(默认 40)": "行數(默認 40)",
    "回答它的提问": "回答它的提問",
    "它当前的选项之一": "它當前的選項之一",
    "中断当前回合": "中斷當前回合",
    "压缩它的上下文(/compact)": "壓縮它的上下文(/compact)",
    "会话(/aca ls 的编号、标题或 id);在会话的串里默认是它,在主频道默认是总台": "會話(/aca ls 的編號、標題或 id);在會話的串裡默認是它,在主頻道默認是總台",
    "摘要里要留下什么(只有 Claude 收)": "摘要裡要留下什麼(只有 Claude 收)",
    "停止会话": "停止會話",
    "启动已停止的会话": "啟動已停止的會話",
    "重启会话": "重啟會話",
    "开始新对话": "開始新對話",
    "重命名会话": "重命名會話",
    "新标题": "新標題",
    "归档会话": "歸檔會話",
    "已知的串及其会话": "已知的串及其會話",
    "收起串:会话已结束或已删除的、闲了 2 小时的、总台和 router 的旧串(会话不动)":
        "收起串:會話已結束或已刪除的、閒了 2 小時的、總台和 router 的舊串(會話不動)",
    "项目:router、频道、各状态的会话数": "項目:router、頻道、各狀態的會話數",
    "各子命令的用途": "各子命令的用途",
}


def chinese(zh):
    # Simplified for zh-CN, traditional for zh-TW
    return {"zh-CN": zh, "zh-TW": TRADITIONAL[zh]}


def option(kind, name, en, zh, required=False, complete=False, **more):
    found = {"type": kind, "name": name, "description": en, "description_localizations": chinese(zh), "required": required}
    if complete:
        found["autocomplete"] = True
    found.update(more)
    return found


def session_option(required=False):
    return option(STRING, "session", "Session (number from /aca ls, title or id); in its thread, that one",
                  "会话(/aca ls 的编号、标题或 id);在会话的串里默认是它", required, True)


# /aca ls show: which sessions, as (value, English name, Chinese name); the first is the default
SHOWS = [("active", "active", "活跃"), ("idle", "idle", "空闲"), ("stopped", "stopped", "已停止"),
         ("recent", "last 24 hours", "最近 24 小时"), ("all", "all", "全部")]

SUBCOMMANDS = [
    ("ls", "Sessions: state, title, id, idle time", "会话列表:状态、标题、id、空闲时长",
     [option(STRING, "show", "Which: active (default), idle, stopped, last 24 hours, all",
             "显示哪些:活跃(默认)、空闲、已停止、最近 24 小时、全部",
             choices=[{"name": en, "value": value, "name_localizations": chinese(zh)} for value, en, zh in SHOWS]),
      option(STRING, "group", "Only this group", "只看这个分组", complete=True)]),
    ("chat", "Open a session's thread", "打开会话的串", [session_option(True)]),
    ("new", "Start a session and say this to it", "新建会话并对它说这句话",
     [option(STRING, "prompt", "What to say to it", "对它说的话", True),
      option(STRING, "tool", "Tool[:account]; default: the new_tool setting, else the desk's", "工具[:账号];默认:new_tool 设置,否则同总台",
             complete=True),
      option(STRING, "group", "Group; default: the one outside projects", "分组;默认:不属于项目的那组", complete=True)]),
    ("show", "State, folder, account, last reply", "状态、目录、账号、最后一条回复", [session_option()]),
    ("screen", "The last lines on its screen", "屏幕的最后几行",
     [session_option(), option(INTEGER, "lines", "How many lines (default 40)", "行数(默认 40)", min_value=1, max_value=200)]),
    ("answer", "Answer what it asks", "回答它的提问",
     [option(STRING, "answer", "One of its current options", "它当前的选项之一", True, True), session_option()]),
    ("interrupt", "Stop its current turn", "中断当前回合", [session_option()]),
    ("compact", "Compact its context (/compact)", "压缩它的上下文(/compact)",
     [option(STRING, "session", "Session (number from /aca ls, title or id); in its thread that one, in the main channel the desk",
             "会话(/aca ls 的编号、标题或 id);在会话的串里默认是它,在主频道默认是总台", complete=True),
      option(STRING, "hint", "What the summary should keep (Claude only)", "摘要里要留下什么(只有 Claude 收)")]),
    ("stop", "Stop the session", "停止会话", [session_option()]),
    ("start", "Start a stopped session", "启动已停止的会话", [session_option()]),
    ("restart", "Restart the session", "重启会话",
     [session_option(), option(BOOLEAN, "fresh", "Start a new conversation", "开始新对话")]),
    ("rename", "Rename the session", "重命名会话", [option(STRING, "title", "New title", "新标题", True), session_option()]),
    ("archive", "Archive the session", "归档会话", [session_option()]),
    ("projects", "Projects: routers, channels, sessions by state", "项目:router、频道、各状态的会话数", []),
    ("threads", "Known threads and their sessions", "已知的串及其会话", []),
    ("tidy", "Archive threads: ended or gone sessions', quiet 2 hours, old desk/router ones (sessions untouched)",
     "收起串:会话已结束或已删除的、闲了 2 小时的、总台和 router 的旧串(会话不动)", []),
    ("help", "What each subcommand does", "各子命令的用途", []),
]

COMMAND = {
    "type": 1, "name": "aca", "description": "aca sessions", "description_localizations": chinese("aca 会话"),
    # Administrators only by default (server settings can give it to others); servers only, not DMs
    "default_member_permissions": "8", "contexts": [0],
    "options": [{"type": SUBCOMMAND, "name": name, "description": en, "description_localizations": chinese(zh), "options": opts}
                for name, en, zh, opts in SUBCOMMANDS],
}

# What Discord leaves out of a command it lists when the value is the default
OMITTED = {"required": False, "autocomplete": False, "options": []}


def same(want, have):
    # Discord adds ids, versions and other fields of its own: only what this file sets is compared
    if isinstance(want, dict):
        if not isinstance(have, dict):
            return False
        for key, value in want.items():
            found = have.get(key, OMITTED.get(key))
            # Guild commands may come back without contexts (Discord documents it for global ones)
            if key == "contexts" and found is None:
                continue
            # Every language as a whole: one missing or one too many is a difference
            if key.endswith("_localizations"):
                if (found or {}) != value:
                    return False
                continue
            if not same(value, found if found is not None else OMITTED.get(key)):
                return False
        return all((default if have.get(key) is None else have[key]) == default for key, default in OMITTED.items() if key not in want)
    if isinstance(want, list):
        return isinstance(have, list) and len(want) == len(have) and all(same(a, b) for a, b in zip(want, have))
    return want == have


def register(app):
    path = f"applications/{app}/guilds/{guild()}/commands"
    if not same([COMMAND], api("GET", path + "?with_localizations=true")):
        api("PUT", path, [COMMAND])


def usage(name, opts):
    shown = [o["name"] if o.get("required") else f"[{o['name']}]" for o in opts]
    return "`/aca " + " ".join([name] + shown) + "`"


def help_text():
    lines = [f"{usage(name, opts)} {tr(zh, en)}" for name, en, zh, opts in SUBCOMMANDS]
    lines.append(tr("在会话的串里,session 默认是这个串的会话。", "In a session's thread, session defaults to that session."))
    lines.append(tr("会话在问你时,在它那里打字就是回答:开头是选项号就选那一项,别的话关掉提问后送给它;权限框里不是允许 / 拒绝的话算拒绝。",
                    "While a session asks you something, typing where it posts answers it: an option's number at the start "
                    "picks it, other words close the question and go to it; in a permission box anything but yes or no denies."))
    if projects_on:
        lines.append(tr("每个有 router 的项目有自己的频道:在那里说的话交给它的 router,session 默认是它,ls 只列这个项目,new 开在这个项目里。",
                        "Each project with a router has a channel of its own: what you say there goes to its router, session "
                        "defaults to it, ls lists that project and new starts there."))
    lines.append(tr("在主频道里,/aca compact 不填 session 就是总台。", "In the main channel, /aca compact without session compacts the desk."))
    lines.append(tr("session 也可以填编号,即你上一次 /aca ls 每行前面的数字(/aca show 2),或者行里的短 id(/aca stop 3f)。",
                    "session also takes a number, the one before each line of your last /aca ls (/aca show 2), or a line's "
                    "short id (/aca stop 3f)."))
    lines.append(tr("点 /aca ls 下面的编号(或在下拉里选)会打开那个会话的卡片。",
                    "Press a number under /aca ls (or pick one in its menu) for that session's card."))
    lines.append(tr("在主频道里提到你一小时内 /aca ls 的编号,总台会知道是哪个会话。",
                    "Mention a number from your /aca ls of the last hour in the main channel, and the desk is told which session it is."))
    return "\n".join(lines)


class Interaction:
    def __init__(self, d):
        self.d = d
        self.id = snowflake(d.get("id"))
        found = d.get("token")
        if not isinstance(found, str) or not re.fullmatch("[A-Za-z0-9._-]+", found):
            raise ValueError("expected an interaction token")
        self.token = found
        self.kind = d.get("type")
        self.channel = d.get("channel_id") or ""
        self.data = d.get("data") or {}
        # None, then "replied", "deferred" (a reply to come) or "updating" (the message a component is on, updated or to be)
        self.answered = None
        # Discord didn't take the first answer: nothing more can be said through it
        self.missed = False

    def hook(self):
        return f"webhooks/{snowflake(self.d.get('application_id'))}/{self.token}"

    def what(self):
        # Which one it is, for the plugin log: the subcommand, or the custom_id of what was pressed
        if self.kind in (2, 4):
            sub = ((self.data.get("options") or [{}])[0] or {}).get("name") or "?"
            return f"/aca {sub}" + (" (autocomplete)" if self.kind == 4 else "")
        return str(self.data.get("custom_id") or "?")[:100]

    def callback(self, kind, data=None):
        body = {"type": kind}
        if data is not None:
            body["data"] = data
        try:
            api("POST", f"interactions/{self.id}/{self.token}/callback", body)
        except AlreadyAnswered:
            pass
        except RuntimeError as err:
            if self.answered is None:
                # A line in the plugin log each time (the same one at most once a minute): which, how late, what Discord said
                self.missed = True
                late = time.time() - made_at(self.id)
                note(tr(f"交互 {self.what()} 未能回应:创建后 {late:.1f} 秒,Discord 回:{err}",
                        f"interaction {self.what()} not answered, {late:.1f}s after it was made: {err}"),
                     key=f"missed {self.what()} {type(err).__name__}", every=60)
            raise
        self.answered = {5: "deferred", 6: "updating", 7: "updating"}.get(kind, "replied")

    def reply(self, content, components=None, public=False):
        if self.answered == "deferred":
            return self.edit(content, components)
        if self.answered == "updating":
            # The pressed message stays as it is; this goes to you alone
            return self.tell(content)
        self.callback(4, body(content, components, public))

    def defer(self, public=False):
        self.callback(5, {} if public else {"flags": EPHEMERAL})

    def edit(self, content, components=None):
        api("PATCH", self.hook() + "/messages/@original", body(content, components, True))

    def tell(self, content):
        # One more message only you see, after this interaction was answered
        api("POST", self.hook(), body(content, None, False))


def body(content, components, public):
    found = {"content": content[:2000], "allowed_mentions": {"parse": []}}
    if not public:
        found["flags"] = EPHEMERAL
    if components is not None:
        found["components"] = components
    return found


def who(ix):
    # The Discord user who used it
    return ((ix.d.get("member") or {}).get("user") or ix.d.get("user") or {}).get("id")


def allowed(ix):
    if not user or who(ix) != user:
        return False
    parent = (ix.d.get("channel") or {}).get("parent_id")
    ours = {channel} | (set(load_projects()) if projects_on else set())
    return ix.channel in ours or parent in ours or bool(session_of(ix.channel))


def interaction(d):
    # Discord takes the first answer for 3 seconds only: every handler answers (or defers) before anything else it asks
    # Discord, and before taking a lock another process may hold while it does (see home_known()); what can take longer
    # comes after, edited into the answer
    ix = Interaction(d)
    try:
        if not allowed(ix):
            if ix.kind == 4:
                ix.callback(8, {"choices": []})
            else:
                ix.reply(tr("你无法使用这个指令", "You can't use this here."))
            return
        {2: command, 3: component, 4: complete}.get(ix.kind, lambda _: None)(ix)
    except Exception as err:
        if ix.missed:
            # Said in the plugin log already; Discord takes nothing more for it
            return
        if ix.kind == 4 or ix.answered == "replied":
            raise
        try:
            ix.reply("✕ " + (str(err) if isinstance(err, Refused) else tr("出错了:", "Failed: ") + str(err)))
        except RuntimeError:
            pass
        if not isinstance(err, Refused):
            raise


def run(*args, stdin=None):
    return subprocess.run([aca] + [str(a) for a in args], capture_output=True, text=True, input=stdin)


def said(found):
    text = (found.stderr.strip() or found.stdout.strip() or f"exit {found.returncode}")
    return text[:1500]


def must(*args):
    found = run(*args)
    if found.returncode:
        raise Refused(said(found))
    return found.stdout


def sessions(group=None, screen=True):
    args = ["ls", "--json"] + ([] if screen else ["--no-screen"]) + (["-g", group] if group else [])
    return json.loads(must(*args) or "[]")


def row_of(key):
    return json.loads(must("show", key, "--json"))


GLYPHS = {"running": "●", "ask": "◆", "unread": "◐", "idle": "○", "error": "✕", "exited": "■", "stopped": "■",
          "archived": "▪", "removed": "·"}


def state_word(s):
    return {
        "running": tr("运行中", "running"), "ask": tr("等待回应", "needs you"), "unread": tr("未读", "unread"),
        "idle": tr("空闲", "idle"), "error": tr("出错", "error"), "exited": tr("已停止", "stopped"),
        "stopped": tr("已停止", "stopped"), "archived": tr("已归档", "archived"), "removed": tr("已删除", "removed"),
    }.get(s, s)


def ago(secs):
    secs = max(0, int(secs))
    for size, zh, en in ((86400, "天", "d"), (3600, "小时", "h"), (60, "分", "m")):
        if secs >= size:
            return f"{secs // size}{tr(zh, en)}"
    return f"{secs}{tr('秒', 's')}"


def md(text):
    return re.sub(r"([\\*_~`|>])", r"\\\1", text)


def title_of(row):
    return row.get("title") or row["id"]


def glyph(row):
    # As aca ls: ☾ for one aca stopped for sitting idle
    return "☾" if row.get("idle_stopped") else GLYPHS.get(row.get("state"), "·")


def active_at(row):
    return row.get("active") or 0


def ranked(rows):
    # Those waiting for you first, then those that failed, unread, running, the rest; within each the latest activity first
    return sorted(rows, key=lambda r: ({"ask": 0, "error": 1, "unread": 2, "running": 3}.get(r.get("state"), 4), -active_at(r)))


def kind(row):
    # Which of active, idle and stopped a session is; a state not known here counts as active, so it isn't hidden by default
    s = row.get("state")
    return "idle" if s == "idle" else "stopped" if s in ("exited", "stopped") else "active"


def listing(rows, show, now):
    # What /aca ls shows: one kind, or everything, ranked; recent = anything that did something in the last 24 hours, latest first
    if show == "recent":
        return sorted((r for r in rows if active_at(r) and now - active_at(r) < 86400), key=lambda r: -active_at(r))
    return ranked(rows if show == "all" else [r for r in rows if kind(r) == show])


def others(rows, show):
    # How many of each kind not shown, those with none left out
    names = {value: tr(zh, en) for value, en, zh in SHOWS}
    counts = [(k, sum(1 for r in rows if kind(r) == k)) for k in ("active", "idle", "stopped") if k != show]
    return " · ".join(f"{names[k]} {n}" for k, n in counts if n)


# A number as /aca ls numbers its lines (from 1, so never with a leading 0)
NUMBER = re.compile("[1-9][0-9]*")


def short_ids(ids):
    # As a terminal's aca ls shows ids: the fewest leading characters that tell each from all the others, at least 2. Only the
    # listed ids are known here, not archived ones (see unique()). One rule more: one that reads as a number some list could
    # reach (37, with 37 sessions or more) would be taken for that line of it, so it goes on until it doesn't (37a, 370)
    found = {}
    for i in ids:
        same = max((len(os.path.commonprefix([i, o])) for o in ids if o != i), default=0)
        n = min(max(same + 1, 2), len(i))
        while n < len(i) and NUMBER.fullmatch(i[:n]) and int(i[:n]) <= len(ids):
            n += 1
        found[i] = i[:n]
    return found


def saved_list(person):
    # The ids this Discord user's last /aca ls numbered, in its order, and when it was made (0: not known); [] before the first
    try:
        found = json.loads(read(lists / snowflake(person)) or "{}")
    except ValueError:
        return [], 0
    if not isinstance(found, dict):
        return [], 0
    ids, at = found.get("ids"), found.get("at")
    ids = [i for i in ids if isinstance(i, str)] if isinstance(ids, list) else []
    return ids, at if isinstance(at, (int, float)) and not isinstance(at, bool) else 0


def listed(ix):
    return saved_list(who(ix))[0]


# A run of digits with no ASCII letter or digit right before or after it (a Chinese character, a space or punctuation is
# fine: 6 in "6现在什么情况了" (how's 6 doing), not 2 in "v2"), and not joined to more digits by . : / - (10:30, 1.5,
# 2026-11-28)
STANDALONE = re.compile(r"(?<![A-Za-z0-9])(?<![0-9][.:/-])[0-9]+(?![A-Za-z0-9])(?![.:/-][0-9])")


def standalone_numbers(words):
    # The numbers standing alone in what you said, each once, in the order said. Up to 4 digits: no list is longer, and
    # Python 3.11+ refuses int() on very long runs of digits
    found = []
    for m in STANDALONE.finditer(words):
        if len(m.group()) <= 4 and NUMBER.fullmatch(m.group()) and int(m.group()) not in found:
            found.append(int(m.group()))
    return found


def naming_numbers(words):
    # What you said in the main channel, for the desk, which can't see your /aca ls: a line after it for each number in it
    # that your list of the last hour has a line for, naming that session. Worded as an if, since the number may mean
    # something else ("3点开会" (meeting at 3)): the desk can tell. Anything else (no list, an older one, a number past it, a
    # session gone since) adds nothing
    numbers = standalone_numbers(words)
    if not numbers:
        return words
    ids, at = saved_list(user)
    if not ids or not at or time.time() - at > LIST_FRESH:
        return words
    lines = []
    for n in numbers:
        if n > len(ids):
            continue
        found = run("show", ids[n - 1], "--json")
        if found.returncode:
            continue
        row = json.loads(found.stdout)
        if row.get("id") != ids[n - 1]:
            continue
        title, group = title_of(row), row.get("group") or ""
        lines.append(tr(f"(如果说的是 /aca ls 的编号:第 {n} 个 = 「{title}」,会话 {row['id']}" + (f",{group} 组" if group else "") + ")",
                        f"(if you mean /aca ls numbers: #{n} = “{title}”, session {row['id']}"
                        + (f", group {group}" if group else "") + ")"))
    return "\n".join([words] + lines)


def unique(given):
    # The listed (not archived) session this is the id or the start of the id of, "" when none or several. Short ids are told
    # apart among these, so they work even where an archived id starts the same way (aca itself would say it matches both)
    ids = [r["id"] for r in sessions(screen=False)]
    if given in ids:
        return given
    hits = [i for i in ids if i.startswith(given)]
    return hits[0] if len(hits) == 1 else ""


def pick(ix, given):
    # A session as named in a command: a number within your last /aca ls is that line's; anything else as aca looks it up (id,
    # start of an id, title). Ids are hex, so a number past your list (or with none) could still start one: it's taken as that
    # only when at least 2 digits (a short id's least) and the start of exactly one id; otherwise there's no such line
    given = str(given).strip()
    number = NUMBER.fullmatch(given)
    if number:
        ids = listed(ix)
        if int(given) <= len(ids):
            return row_of(ids[int(given) - 1])
    if not number or len(given) >= 2:
        found = unique(given)
        if found:
            return row_of(found)
    if not number:
        return row_of(given)
    if len(given) >= 2:
        found = run("show", given, "--json")
        if found.returncode == 0:
            row = json.loads(found.stdout)
            if row.get("id", "").startswith(given):
                return row
    raise Refused(tr(f"没有第 {given} 个(先 /aca ls)", f"There's no #{given} (/aca ls first)"))


def fit(lines, room=2000):
    # As many lines as fit in one message, then how many are left
    out = []
    for i, line in enumerate(lines):
        left = len(lines) - i
        rest = tr(f"… 还有 {left} 个", f"… {left} more")
        if len("\n".join(out + [line])) + len(rest) + 1 > room:
            return "\n".join(out + [rest])
        out.append(line)
    return "\n".join(out)


def group_name(row):
    return row.get("group") or tr("(未分组)", "(no group)")


def here(ix, opts):
    # The session named, or the one whose thread this is
    given = opts.get("session")
    if given:
        return pick(ix, given)
    mine = default_session(ix)
    if mine:
        return row_of(mine)
    if channel_group(ix.channel):
        raise Refused(tr("这个项目现在没有 router:请指定 session", "This project has no router now: name the session."))
    raise Refused(tr("在主线里使用时需要指定 session", "In the main channel, name the session."))


def default_session(ix):
    # The session a command used here is about when none is named: the thread's, or in a project channel its router
    mine = session_of(ix.channel)
    if mine:
        return mine
    group = channel_group(ix.channel)
    return layout()["projects"].get(group, "") if group else ""


def open_thread(row):
    # The session's thread, made when it has none and reopened when it was archived; from now on it gets the session's
    # events even as a worker. The desk and a project's router: the channel they're in charge of
    session = session_id(row["id"])
    lay = layout()
    home = home_of(row, lay)
    if home:
        return home
    record = records / session
    name = thread_name(row.get("title") or "", session)
    with lock("session-" + session):
        thread = read(record)
        if thread:
            try:
                info = api("GET", "channels/" + thread)
                if re.fullmatch("[0-9]+", str(info.get("parent_id") or "")):
                    save(parents / thread, str(info["parent_id"]))
                # Under another channel than its project's: a new thread there instead (see rehomed())
                moved = rehomed(record, thread, name, row, lay)
                if moved == thread and (info.get("thread_metadata") or {}).get("archived"):
                    api("PATCH", "channels/" + thread, {"archived": False})
                thread = moved
            except UnknownChannel:
                forget(record, thread)
                thread = ""
        if not thread:
            thread = create(record, name, parent_of(row, lay))
        save(chats / session, thread)
    return thread


def in_its_thread(ix, row):
    # Used where the session's messages are (going by what's written down, see home_known())
    thread = place_known(row, layout())
    return bool(thread) and thread == ix.channel


def done(ix, row, line):
    # An action leaves a line in the session's thread: the reply itself when used there, otherwise a message there and a
    # reply only you see. The desk and a project's router: their channel
    thread = place_of(row, layout())
    if thread and thread == ix.channel:
        return ix.reply(line, public=True)
    if thread:
        try:
            message(thread, line)
            line += f" · <#{thread}>"
        except UnknownChannel:
            pass
    ix.reply(line)


def ls_line(n, row, short, now, lay):
    # **3** ◆ title `3f` · group · 5m · #thread (the channel for the desk and project routers)
    line = f"**{n}** {glyph(row)} {md(title_of(row))} `{short}`"
    if row.get("group"):
        line += " · " + md(row["group"])
    if row.get("state") != "running" and active_at(row):
        line += " · " + ago(now - active_at(row))
    thread = place_known(row, lay) if re.fullmatch("[a-zA-Z0-9_-]+", row["id"]) else ""
    if thread:
        line += f" · <#{thread}>"
    return line


def ls_components(shown):
    # Under the list: a button for each of the first 20 numbers, five to a row, then the menu of the first 25 (each says its
    # number and group). Either shows that session's card; they name it by id, so they still work after another ls
    if not shown:
        return None
    numbers = [button(f"aca:card:{session_id(r['id'])}", str(n)) for n, r in enumerate(shown[:20], 1)]
    picks = [{"label": f"{n} {title_of(r)}"[:100], "value": r["id"],
              "description": f"{group_name(r)} · {state_word(r.get('state'))} · {r['id']}"[:100]}
             for n, r in enumerate(shown[:25], 1)]
    menu = {"type": 3, "custom_id": "aca:card", "placeholder": tr("选择会话", "Choose a session"), "options": picks}
    return action_rows(numbers) + [{"type": 1, "components": [menu]}]


def do_ls(ix, opts):
    # One line per session, numbered; the numbers are kept for you (see pick()) until your next ls, and named for the desk
    # when you mention one in the main channel within the hour (see naming_numbers()). The last line counts the kinds not shown
    show = str(opts.get("show") or SHOWS[0][0])
    if show not in [value for value, _, _ in SHOWS]:
        raise Refused(tr(f"show 不能是 {show}", f"show can't be {show}"))
    # In a project channel, that project's sessions unless another group is named
    group = opts.get("group") or channel_group(ix.channel) or None
    everyone = sessions()
    rows = [r for r in everyone if r.get("group", "") == group] if group else everyone
    if group and not rows:
        # aca says so when there's no such group
        sessions(group, screen=False)
    now = time.time()
    shown = listing(rows, show, now)
    save(lists / snowflake(who(ix)),
         json.dumps({"show": show, "group": group or "", "ids": [r["id"] for r in shown], "at": int(now)}))
    shorts = short_ids([r["id"] for r in everyone])
    lay = layout()
    lines = [ls_line(n, r, shorts[r["id"]], now, lay) for n, r in enumerate(shown, 1)]
    rest = others(rows, show)
    tail = "-# " + rest if rest else ""
    text = "\n".join(t for t in (fit(lines, 2000 - (len(tail) + 1 if tail else 0)), tail) if t)
    ix.reply(text or tr("没有会话", "No sessions"), ls_components(shown))


def do_chat(ix, opts):
    open_chat(ix, here(ix, opts))


def desk_tool(scratch):
    router = (scratch or {}).get("router")
    if not router:
        raise Refused(tr("未设置 new_tool,也没有总台:请用 tool 指定", "No new_tool setting and no desk: give a tool."))
    row = row_of(router)
    return row["tool"] + (":" + row["account"] if row.get("account") else "")


def do_new(ix, opts):
    ix.defer()
    words = str(opts.get("prompt") or "")
    if not words.strip():
        raise Refused(tr("prompt 不能为空", "The prompt can't be empty."))
    groups = json.loads(must("group", "ls", "--json") or "[]")
    scratch = next((g for g in groups if g.get("scratch") is True), None)
    # In a project channel: that project, in the folder and with the tool its router's start would use
    project = "" if opts.get("group") else channel_group(ix.channel)
    group = str(opts.get("group") or project or (scratch or {}).get("path") or "")
    there = next((g for g in groups if g.get("path") == group), None)
    if project:
        folder = must("router-default", project, "dir").strip()
        tool = str(opts.get("tool") or "").strip() or must("router-default", project, "tool").strip()
    else:
        folder = (there or {}).get("default_path") or (scratch or {}).get("default_path") or str(Path.home())
        tool = str(opts.get("tool") or env.get("ACA_SETTING_NEW_TOOL") or "").strip() or desk_tool(scratch)
    args = ["new", tool, folder, "--parent", "-", "--say", words] + (["-g", group] if group else [])
    session = must(*args).strip().splitlines()[-1]
    thread = open_thread(row_of(session))
    message(thread, ("❯ " + words)[:2000])
    ix.reply(f"<#{thread}>")


def do_show(ix, opts):
    row = here(ix, opts)
    account = row.get("tool", "") + (":" + row["account"] if row.get("account") else "")
    head = (f"{glyph(row)} **{md(title_of(row))}** `{row['id']}`\n"
            f"{state_word(row.get('state'))} · {account} · `{row.get('dir', '')}`")
    last = run("output", row["id"]).stdout.strip()
    if last:
        head += "\n>>> " + clip(discord_md(last), 2000 - len(head) - 5)
    ix.reply(head)


# A run of rule characters longer than this (Claude draws its rules across the whole width) is cut down to it
RULE_RUN = 20


def clean_screen(text):
    # A screen as it reads on a phone: no spaces at the ends of lines, long rules shortened, no blank lines at the top and
    # none twice in a row
    lines = []
    for line in text.split("\n"):
        line = re.sub(r"([─━═])\1{%d,}" % RULE_RUN, lambda m: m.group(1) * RULE_RUN, line.rstrip())
        if line or lines and lines[-1]:
            lines.append(line)
    return "\n".join(lines)


def code_block(text):
    text = clean_screen(text).rstrip("\n").replace("```", "`​``")
    room = 2000 - 8
    if len(text) > room:
        # The bottom of the screen is what matters: cut from the top, at a line break
        text = text[-room:]
        text = text[text.find("\n") + 1:] if "\n" in text else text
    return f"```\n{text}\n```"


def do_screen(ix, opts, row=None):
    row = row or here(ix, opts)
    ix.defer()
    shown = must("screen", row["id"], "-n", int(opts.get("lines") or 40))
    ix.reply(code_block(shown))


def do_answer(ix, opts):
    row = here(ix, opts)
    ix.defer(in_its_thread(ix, row))
    out = must("answer", row["id"], str(opts.get("answer") or ""))
    done(ix, row, "↩ " + (out.strip().splitlines() or [""])[-1])


def do_interrupt(ix, opts, row=None):
    row = row or here(ix, opts)
    ix.defer(in_its_thread(ix, row))
    must("interrupt", row["id"])
    done(ix, row, "⏸ " + tr("已中断当前回合", "Interrupted its turn"))


def desk_row():
    # The desk: the router of the group that sessions belonging to no project start in
    groups = json.loads(must("group", "ls", "--json") or "[]")
    router = next((g.get("router") for g in groups if g.get("scratch") is True), None)
    if not router:
        raise Refused(tr("还没有总台", "There's no desk yet."))
    return row_of(router)


def post_line(ix, row, line):
    # One more line after the reply: where done() put it (the session's thread; the desk's or a project router's channel), or
    # to you alone when it has none
    thread = place_of(row, layout())
    if thread:
        try:
            return message(thread, line)
        except UnknownChannel:
            pass
    ix.tell(line)


def compacted(ix, row, p):
    # The compaction /aca compact started: once it's over, a line where its start was said
    rest, error = p.communicate()
    finished = p.returncode == 0 and '"done"' in rest
    error = error.strip() or rest.strip() or f"exit {p.returncode}"
    try:
        post_line(ix, row, "✓ " + tr("已压缩", "Compacted") if finished else "✕ " + error[:1500])
    except Exception as err:
        note(str(err) or type(err).__name__)


def do_compact(ix, opts, row=None):
    # In the main channel with no session given: the desk. One running a turn, or waiting for an answer, is compacted once that
    # turn ends. Started now: aca waits for it to finish (--done), and a thread here says so then
    if not row and not opts.get("session") and ix.channel == channel:
        row = desk_row()
    row = row or here(ix, opts)
    ix.defer(in_its_thread(ix, row))
    hint = str(opts.get("hint") or "").strip()
    args = [aca, "compact", row["id"]] + ([hint] if hint else []) + ["--after-turn", "--done", "--json"]
    p = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        step = json.loads(p.stdout.readline() or "{}").get("compact")
    except ValueError:
        step = None
    if step not in ("started", "after_turn"):
        rest, error = p.communicate()
        raise Refused((error.strip() or rest.strip() or f"exit {p.returncode}")[:1500])
    if step == "after_turn":
        p.communicate()
        return done(ix, row, "🗜 " + tr("这一轮结束后压缩", "Compacting once this turn ends"))
    done(ix, row, "🗜 " + tr("已开始压缩", "Compacting"))
    threading.Thread(target=compacted, args=(ix, row, p)).start()


def lifecycle(verb, line):
    # row: the session a card's button named, instead of the session option
    def act(ix, opts, row=None):
        row = row or here(ix, opts)
        ix.defer(in_its_thread(ix, row))
        fresh = verb == "restart" and opts.get("fresh") is True
        # Stopping: its session.stopped event archives the thread, and waits for this lock to do it, so the line saying it
        # stopped goes in first instead of reopening the thread after
        with lock("session-" + session_id(row["id"])) if verb == "stop" else nullcontext():
            must(*([verb, row["id"]] + (["--fresh"] if fresh else [])))
            done(ix, row, line() + (tr("(新对话)", " (new conversation)") if fresh else ""))
    return act


def do_rename(ix, opts):
    row = here(ix, opts)
    title = str(opts.get("title") or "").strip()
    if not title:
        raise Refused(tr("标题不能为空", "The title can't be empty."))
    ix.defer(in_its_thread(ix, row))
    must("rename", row["id"], title)
    done(ix, row, "✎ " + tr(f"已重命名为「{title}」", f"Renamed to “{title}”"))


def do_archive(ix, opts):
    # Always answered only to you: the thread closes with the session, and the line in it is the last message
    row = here(ix, opts)
    ix.defer()
    must("archive", row["id"])
    line = "▪ " + tr("已归档", "Archived")
    thread = thread_of(row["id"])
    if thread:
        try:
            message(thread, line)
            # The archived event closes it too; posting the line may have reopened it if that came first
            update_thread(thread, {"archived": True})
            line += f" · <#{thread}>"
        except UnknownChannel:
            pass
    ix.reply(line)


def thread_rows(listed=None):
    # Each known thread as (session, thread, what its session is now, title); listed: aca ls's rows by id, when at hand
    listed = {r["id"]: r for r in sessions()} if listed is None else listed
    rows = []
    for record in sorted(records.glob("[!.]*")):
        thread = read(record)
        if not thread:
            continue
        session, row = record.name, listed.get(record.name)
        if row:
            rows.append((session, thread, row.get("state"), title_of(row)))
            continue
        # Not listed: archived when aca still has it, removed when it doesn't
        found = run("show", session, "--json")
        if found.returncode == 0:
            rows.append((session, thread, "archived", title_of(json.loads(found.stdout))))
        else:
            rows.append((session, thread, "removed", session))
    return rows


def threads_text(rows):
    lines = [f"<#{thread}> · {md(title)} `{session}` · {state_word(status)}" for session, thread, status, title in rows]
    return fit(lines) or tr("还没有串", "No threads yet")


def tidy_button():
    return action_rows([button("aca:tidy", tr("收起闲置和已结束的", "Archive idle and ended"))])


# How long a session and its thread have to be quiet before the thread is archived
QUIET = 7200


def last_said(found, thread):
    # When a thread last had a message (Discord's active thread as listed, None when it isn't open), or was made
    last = (found or {}).get("last_message_id")
    return made_at(last if isinstance(last, str) and re.fullmatch("[0-9]+", last) else thread)


def due(rows, listed, open_now, lay):
    # The known threads to archive, as rows: their session ended (stopped, its program exited, archived, removed); idle or
    # unread, neither it nor its thread active for QUIET; or the desk's or a project router's own, from before it posted in
    # its channel. Running, waiting for you or failed: kept
    now = time.time()
    out = []
    for session, thread, status, title in rows:
        row = listed.get(session)
        quiet = (status in ("idle", "unread") and now - active_at(row or {}) >= QUIET
                 and now - last_said(open_now.get(thread), thread) >= QUIET)
        if status in STOPPED + ("archived", "removed") or quiet or row and home_known(row, lay):
            out.append((session, thread, status, title))
    return out


def strays(known, open_now):
    # Threads the bot made under the desk channel or a project channel that no session has any more (its record gone with
    # it): (thread, name). Anyone else's are left alone
    homes = {channel} | (set(load_projects()) if projects_on else set())
    found = [t for i, t in open_now.items() if i not in known and t.get("parent_id") in homes and t.get("owner_id")]
    if not found:
        return []
    bot = bot_self()[0]
    return [(t["id"], str(t.get("name") or t["id"])) for t in found if t["owner_id"] == bot]


def tidy(only=None):
    # Archives threads, nothing else: Discord keeps them, a new message opens one again, and no session is stopped, archived
    # or removed. Which (see due() and strays()), or with only (session ids) those sessions' own. Only a removed session's
    # record is forgotten. Returns the titles of the threads archived
    listed = {r["id"]: r for r in sessions()}
    rows = thread_rows(listed)
    open_now = {t.get("id"): t for t in active_threads() if isinstance(t, dict)}
    if only is None:
        picked = due(rows, listed, open_now, layout()) + [("", t, "", name) for t, name in strays({r[1] for r in rows}, open_now)]
    else:
        picked = sorted((r for r in rows if r[0] in only), key=lambda r: only.index(r[0]))
    titles = []
    for session, thread, status, title in picked:
        with lock("session-" + session) if session else nullcontext():
            if thread in open_now:
                try:
                    api("PATCH", "channels/" + thread, {"archived": True})
                    titles.append(title)
                except (UnknownChannel, ArchivedThread):
                    # Gone, or archived meanwhile
                    pass
            if status == "removed":
                forget(records / session, thread)
                (chats / session).unlink(missing_ok=True)
    return titles


def tidied(count):
    return tr(f"已收起 {count} 个串", f"Archived {count} threads")


def do_threads(ix, opts):
    ix.defer()
    rows = thread_rows()
    # Whether any is due takes asking Discord which are open: the button is there whenever there are threads
    ix.reply(threads_text(rows), tidy_button() if rows else None)


def do_tidy(ix, opts):
    ix.defer()
    ix.reply(tidied(len(tidy())))


def tidy_cmd():
    # The desk's tool (aca.discord's `tidy`): archives the threads due now, or only those of the sessions named (ids,
    # prefixes or titles, apart by spaces or commas), as /aca tidy does; says how many, and which
    keys = [k for k in re.split(r"[\s,，、]+", env.get("ACA_ARG_SESSIONS", "")) if k]
    ids, said = [], []
    for key in keys:
        found = run("show", key, "--json")
        if found.returncode:
            said.append(tr(f"没有会话 {key}", f"No session {key}"))
            continue
        row = json.loads(found.stdout)
        ids.append(row["id"])
        if not thread_of(row["id"]):
            said.append(tr(f"「{title_of(row)}」没有串", f"“{title_of(row)}” has no thread"))
    titles = tidy(ids) if keys else tidy()
    head = tr(f"收起了 {len(titles)} 个串", f"Archived {len(titles)} threads")
    print("\n".join([head + (tr(":", ": ") + tr("、", ", ").join(titles) if titles else "")] + said))


def do_help(ix, opts):
    ix.reply(help_text())


def state_counts(rows):
    # How many are running, waiting for you, idle (finished, failed or unread too) and stopped, those at 0 left out
    names = [("running", tr("在跑", "running")), ("ask", tr("等你", "needs you")), ("idle", tr("空闲", "idle")),
             ("stopped", tr("已停", "stopped"))]
    kinds = ["running" if s == "running" else "ask" if s == "ask" else "stopped" if s in STOPPED else "idle"
             for s in (r.get("state") for r in rows)]
    return [f"{name} {kinds.count(k)}" for k, name in names if kinds.count(k)]


def in_small(lead, names, room):
    # -# lead a · b · c: as many names as fit in room, then how many more
    for n in range(len(names), 0, -1):
        rest = len(names) - n
        line = "-# " + lead + " · ".join(names[:n]) + (tr(f" … 还有 {rest} 个", f" … {rest} more") if rest else "")
        if len(line) <= room:
            return line
    return "-# " + lead + tr(f"… 还有 {len(names)} 个", f"… {len(names)} more")


def do_projects(ix, opts):
    # The desk, then each group with a router in aca's order: its router's state, its channel (as written down), how many
    # of its other sessions are in each state; the groups without one in small text last. A button per router (the desk
    # first) shows its card. Everything, wherever it's used
    lay = layout()
    rows = sessions(screen=False)
    by_id = {r["id"]: r for r in rows}
    chans = {v["group"]: k for k, v in load_projects().items()} if projects_on else {}
    desk = lay["routers"].get(lay["scratch"], "") if lay["scratch"] else ""
    head = f"**{tr('总台', 'Desk')}**"
    if desk in by_id:
        lines = [f"{head} · {glyph(by_id[desk])} {state_word(by_id[desk].get('state'))} · <#{channel}>"]
        routers = [(tr("总台", "Desk"), desk)]
    else:
        lines, routers = [f"{head} · {tr('还没有', 'none yet')} · <#{channel}>"], []
    bare = []
    for g in lay["groups"]:
        path = g.get("path") or ""
        if not path or path == lay["scratch"]:
            continue
        router = lay["projects"].get(path)
        if not router:
            bare.append(md(path))
            continue
        r = by_id.get(router) or {}
        parts = [f"**{md(path)}**", f"{glyph(r)} {state_word(r.get('state'))}"]
        if chans.get(path):
            parts.append(f"<#{chans[path]}>")
        parts += state_counts([x for x in rows if x.get("group", "") == path and x["id"] != router])
        lines.append(" · ".join(parts))
        routers.append((path, router))
    tail = in_small(tr("没有 router:", "No router: "), bare, 400) if bare else ""
    text = "\n".join(t for t in (fit(lines, MESSAGE - (len(tail) + 1 if tail else 0)), tail) if t)
    picks = [button(f"aca:card:{session_id(r)}", label) for label, r in routers[:20]]
    ix.reply(text, action_rows(picks) if picks else None)


do_stop = lifecycle("stop", lambda: "■ " + tr("已停止", "Stopped"))
do_start = lifecycle("start", lambda: "▶ " + tr("已启动", "Started"))

HANDLERS = {
    "ls": do_ls, "chat": do_chat, "new": do_new, "show": do_show, "screen": do_screen, "answer": do_answer,
    "interrupt": do_interrupt, "compact": do_compact, "rename": do_rename, "archive": do_archive, "threads": do_threads, "tidy": do_tidy,
    "help": do_help, "stop": do_stop, "start": do_start, "projects": do_projects,
    "restart": lifecycle("restart", lambda: "↻ " + tr("已重启", "Restarted")),
}


# --- A session's card: what a number under /aca ls (or its menu) shows, only to you ---

# How much of its last reply a card quotes
CARD_REPLY = 600


def still_there(session):
    # The session a button names, None once it's gone; aca's other refusals are said as they are
    found = run("show", session, "--json")
    if found.returncode:
        if said(found) in (f"no session {session}", f"没有会话 {session}"):
            return None
        raise Refused(said(found))
    row = json.loads(found.stdout)
    return row if row.get("id") == session else None


def card_actions(row):
    # One row, by its state: its thread and screen; interrupting while it runs a turn; compacting while it could be typed
    # into; stopping while it's up, starting once it's stopped. A stopped or archived session has no screen to look at
    s, st = session_id(row["id"]), row.get("state")
    stopped, ended = st in ("exited", "stopped"), st in ("archived", "removed")
    items = [button(f"aca:open:{s}", tr("打开串", "Open thread"), 1)]
    if not stopped and not ended:
        items.append(button(f"aca:scr:{s}", tr("看屏幕", "Screen")))
    if st == "running":
        items.append(button(f"aca:int:{s}", tr("打断", "Interrupt")))
    # Only where it could be typed into: idle, finished, failed
    if st in ("idle", "unread", "error"):
        items.append(button(f"aca:compact:{s}", tr("压缩", "Compact")))
    if stopped:
        items.append(button(f"aca:start:{s}", tr("启动", "Start"), 3))
    elif not ended:
        items.append(button(f"aca:stop:{s}", tr("停止", "Stop"), 4))
    return action_rows(items)


def card(row):
    # What /aca show says, shorter: state, title, short id, group; state, account, idle time; its last reply, cut. While it
    # waits for you, the question last, with the buttons that answer it (without their Screen: the card's own row has it)
    s = session_id(row["id"])
    ids = [r["id"] for r in sessions(screen=False)]
    short = short_ids(ids if s in ids else ids + [s])[s]
    head = f"{glyph(row)} **{md(title_of(row))}** `{short}`" + (" · " + md(row["group"]) if row.get("group") else "")
    account = row.get("tool", "") + (":" + row["account"] if row.get("account") else "")
    facts = [state_word(row.get("state")), account]
    if row.get("state") != "running" and active_at(row):
        facts.append(ago(time.time() - active_at(row)))
    top = "\n".join([head, " · ".join(f for f in facts if f)])
    asking = (row.get("run") or {}) if row.get("state") == "ask" else {}
    question = "? " + clip(discord_md(asking.get("ask") or ""), 1000) if asking.get("ask") else ""
    room = min(CARD_REPLY, 2000 - len(top) - len(question) - 2)
    last = run("output", s).stdout.strip()
    reply = quoted(discord_md(last), room) if last and room > 1 else ""
    text = "\n".join(t for t in (top, reply, question) if t)
    rows = []
    if asking:
        look = f"aca:scr:{s}"
        data = {"ask": asking.get("ask"), "kind": asking.get("ask_kind"), "options": asking.get("ask_opts")}
        for r in ask_buttons(s, data, row) or []:
            kept = [c for c in r["components"] if c.get("custom_id") != look]
            if kept:
                rows.append({"type": 1, "components": kept})
    return text, rows + card_actions(row)


def card_rows(msg):
    # The card's own row on the message a button is on ([] on any other message): kept when a question on a card is answered
    return [r for r in msg.get("components") or [] if isinstance(r, dict)
            and any(str(c.get("custom_id") or "").startswith("aca:open:") for c in r.get("components") or [] if isinstance(c, dict))]


def show_card(ix, row):
    ix.defer()
    text, rows = card(row)
    ix.reply(text, rows)


def open_chat(ix, row):
    # The desk's and a project router's channel, when written down, at once; a thread to open (or make, or move) after
    # deferring
    home = home_known(row, layout())
    if not home:
        ix.defer()
    ix.reply(f"<#{home or open_thread(row)}>")


# A card's buttons (and Screen on a question's message), as aca:<verb>:<session id>: what each does, as its subcommand does
CARD_VERBS = {
    "card": show_card, "open": open_chat, "scr": lambda ix, row: do_screen(ix, {}, row),
    "int": lambda ix, row: do_interrupt(ix, {}, row), "compact": lambda ix, row: do_compact(ix, {}, row),
    "stop": lambda ix, row: do_stop(ix, {}, row),
    "start": lambda ix, row: do_start(ix, {}, row),
}


def subcommand(ix):
    if ix.data.get("name") != "aca":
        raise Refused(tr("未知指令", "Unknown command."))
    sub = (ix.data.get("options") or [{}])[0]
    return sub.get("name"), {o.get("name"): o for o in sub.get("options") or []}


def command(ix):
    name, opts = subcommand(ix)
    handler = HANDLERS.get(name)
    if not handler:
        raise Refused(tr("未知指令", "Unknown command."))
    handler(ix, {k: o.get("value") for k, o in opts.items()})


def matching(choices, query):
    q = query.lower()
    return [c for c in choices if q in c["name"].lower() or q in str(c["value"]).lower()][:25]


def session_choice(n, row):
    # 3 ◆ title · group (the number only for one your last /aca ls numbered)
    group = " · " + row["group"] if row.get("group") else ""
    return {"name": f"{str(n) + ' ' if n else ''}{glyph(row)} {title_of(row)}{group}"[:100], "value": row["id"]}


def session_choices(ix, query):
    # Nothing typed: your last /aca ls in its order, or without one the active sessions, then the other recent ones. Typed:
    # every session whose number, title, id or group has it, that number itself first
    rows = sessions(screen=False)
    by_id = {r["id"]: r for r in rows}
    numbered = [(n, by_id[i]) for n, i in enumerate(listed(ix), 1) if i in by_id]
    if not query:
        if numbered:
            return [session_choice(n, r) for n, r in numbered[:25]]
        now = time.time()
        first = listing(rows, "active", now)
        taken = {r["id"] for r in first}
        return [session_choice(None, r) for r in (first + [r for r in listing(rows, "recent", now) if r["id"] not in taken])[:25]]
    q = query.lower()
    taken = {r["id"] for _, r in numbered}
    pool = numbered + [(None, r) for r in ranked(rows) if r["id"] not in taken]
    hits = [(n, r) for n, r in pool if n and str(n).startswith(q) or q in title_of(r).lower() or q in r["id"].lower()
            or q in (r.get("group") or "").lower()]
    hits.sort(key=lambda h: str(h[0]) != q)
    return [session_choice(n, r) for n, r in hits[:25]]


def answer_choices(ix, opts, query):
    given = (opts.get("session") or {}).get("value")
    key = pick(ix, given)["id"] if given else default_session(ix)
    if not key:
        return []
    shown = run("answer", str(key)).stdout
    picks = [{"name": f"{n} {text}"[:100], "value": n} for n, text in re.findall(r"(?m)^  ([0-9]+) (.*)$", shown)]
    if "yes|no" in shown:
        picks = [{"name": tr("允许 (yes)", "Allow (yes)"), "value": "yes"}, {"name": tr("拒绝 (no)", "Deny (no)"), "value": "no"}]
    return matching(picks, query)


def group_choices(query):
    groups = json.loads(must("group", "ls", "--json") or "[]")
    return matching([{"name": g["path"][:100], "value": g["path"][:100]} for g in groups if g.get("path")], query)


def tool_choices(query):
    names = [n.strip() for n in must("names").splitlines() if n.strip()]
    picks = matching([{"name": n, "value": n} for n in names], query)
    # tool:account isn't listed: what you typed stays a choice
    if query and query not in names:
        picks = [{"name": query[:100], "value": query[:100]}] + picks[:24]
    return picks


def complete(ix):
    _, opts = subcommand(ix)
    focused = next((o for o in opts.values() if o.get("focused")), None)
    choices = []
    if focused:
        query = str(focused.get("value") or "").strip()
        name = focused.get("name")
        offer = {"group": group_choices, "tool": tool_choices}.get(name)
        try:
            if name == "answer":
                choices = answer_choices(ix, opts, query)
            elif name == "session":
                choices = session_choices(ix, query)
            else:
                choices = offer(query) if offer else []
        except Refused:
            # aca said no (a missing session): nothing to offer
            choices = []
    ix.callback(8, {"choices": choices})


def component(ix):
    cid = str(ix.data.get("custom_id") or "")
    values = ix.data.get("values") or []
    parts = cid.split(":")
    if cid == "aca:chat" and values:
        # The menu under an ls reply posted before the cards (still on your screen after an upgrade): opens the thread
        open_chat(ix, row_of(str(values[0])))
    elif cid == "aca:card" and values:
        on_session(ix, "card", str(values[0]))
    elif cid == "aca:tidy":
        ix.callback(6)
        count = len(tidy())
        ix.edit(threads_text(thread_rows()) + "\n" + tidied(count), [])
    elif parts[:2] == ["aca", "ans"] and len(parts) in (4, 5):
        pick = parts[4] if len(parts) == 5 else str(values[0]) if values else ""
        press(ix, session_id(parts[2]), parts[3], pick)
    elif parts[0] == "aca" and len(parts) == 3 and parts[1] in CARD_VERBS:
        on_session(ix, parts[1], parts[2])


def on_session(ix, verb, session):
    row = still_there(session_id(session))
    if not row:
        return ix.reply(tr("这个会话已经不在了", "This session no longer exists."))
    CARD_VERBS[verb](ix, row)


# What a component sent back in a message carries that this file sets (Discord adds fields of its own)
COMPONENT_KEYS = ("type", "style", "label", "custom_id", "placeholder", "options", "components", "value", "description",
                  "url", "disabled", "min_values", "max_values")


def as_sent(rows):
    # A message's components as they can be sent again
    def clean(c):
        return {k: (as_sent(v) if isinstance(v, list) else v) for k, v in c.items() if k in COMPONENT_KEYS}
    return [clean(c) for c in rows or [] if isinstance(c, dict)]


def picked_label(msg, cid, session, pick):
    # What the button pressed (or the option picked) says: "1 A", "允许"; as this message's buttons were made when it
    # doesn't carry them (the record of the question posted last, when it's this one)
    for r in msg.get("components") or []:
        for c in (r.get("components") or []) if isinstance(r, dict) else []:
            if not isinstance(c, dict) or c.get("custom_id") != cid:
                continue
            if c.get("type") == 3:
                return next((o.get("label") for o in c.get("options") or [] if o.get("value") == pick), pick)
            return c.get("label") or pick
    rec = load_ask(session)
    if rec.get("message") != msg.get("id"):
        rec = {}
    options = rec.get("options") or []
    if pick.isdigit() and 0 < int(pick) <= len(options):
        return f"{pick} {options[int(pick) - 1]}"
    return answer_word(rec.get("kind"), pick)


def press(ix, session, fp, pick):
    # A question's button: the message says at once that it's being answered, its buttons gone (on a card, only you see
    # it: its own row stays), then it's answered only while the session still asks that question. Answered: it says what;
    # changed: it says so; aca couldn't: the buttons come back and only you are told why
    msg = ix.d.get("message") or {}
    content, msg_id = msg.get("content") or "", msg.get("id") or ""
    kept = card_rows(msg)
    label = picked_label(msg, str(ix.data.get("custom_id") or ""), session, pick)
    ix.callback(7, {"content": with_line(content, "… " + tr(f"正在回答:{label}", f"Answering: {label}")),
                    "components": as_sent(kept), "allowed_mentions": {"parse": []}})
    with lock("session-" + session):
        rec = load_ask(session)
        ours = rec if rec.get("message") == msg_id else {}
        now = run("show", session, "--json")
        row = json.loads(now.stdout) if now.returncode == 0 else {}
        asking = row.get("run") or {}
        same_question = row.get("state") == "ask" and fingerprint(asking.get("ask"), asking.get("ask_kind"), asking.get("ask_opts")) == fp
        if ours:
            # Answered from here: the ask.answered hook leaves this message to this reply
            (asks / session).unlink(missing_ok=True)
    if not same_question:
        ix.edit(with_line(content, tr("问题已变化,未回答", "The question has changed; nothing was answered.")), as_sent(kept))
        return
    out = run("answer", session, pick)
    if out.returncode:
        if ours:
            save(asks / session, json.dumps(ours, ensure_ascii=False))
        ix.edit(content, as_sent(msg.get("components")))
        ix.tell("✕ " + said(out))
        return
    kind, options = asking.get("ask_kind"), asking.get("ask_opts") or []
    shown = f"{pick} {options[int(pick) - 1]}" if pick.isdigit() and 0 < int(pick) <= len(options) else answer_word(kind, pick)
    ix.edit(with_line(content, "✓ " + tr(f"已回答:{shown}", f"Answered: {shown}")), as_sent(kept))


def event():
    # Acts for you, as the bot does, not for whichever session this was run from
    env["ACA_SESSION_ID"] = ""
    failed = False
    for line in sys.stdin:
        if not line.strip():
            continue
        try:
            handle(json.loads(line))
        except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.CalledProcessError) as error:
            print(f"aca.discord: {error}", flush=True)
            failed = True
    if failed:
        sys.exit(1)


def ready(action):
    if not state.is_absolute():
        raise ValueError("expected ACA_PLUGIN_STATE_DIR to be an absolute path")
    snowflake(channel)
    if action != "post":
        snowflake(user)
    state.mkdir(parents=True, exist_ok=True)


def main():
    action = sys.argv[1] if len(sys.argv) > 1 else "pull"
    ready(action)
    try:
        {"post": post, "pull": pull, "check": check, "event": event, "tidy": tidy_cmd}[action]()
    except Unreachable:
        # A timer retries its saved position on the next tick.
        if action != "pull":
            raise


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"aca.discord: {error}")
        sys.exit(1)
