"""Exercise ACA visits with two independent terminal PTYs."""
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import time

aca, outer, case = sys.argv[1:]
inner = os.environ["ACA_TMUX_SOCKET"]


def run(*args):
    p = subprocess.run(args, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=10)
    assert p.returncode == 0, (args, p.returncode, p.stderr)
    return p.stdout.strip()


def tm(*args, socket=inner):
    return run("tmux", "-u", "-L", socket, "-f", "/dev/null", *args)


def terminal(*args):
    return tm(*args, socket=outer)


def wait(read, ready):
    deadline = time.monotonic() + 8
    while True:
        value = read()
        if ready(value):
            return value
        if time.monotonic() >= deadline:
            raise TimeoutError(value if isinstance(value, dict) else "readiness timeout")
        time.sleep(.04)


def screen(pane):
    return tm("capture-pane", "-p", "-t", pane)


def place(pane):
    return tm("display-message", "-p", "-t", pane, "#{session_id} #{window_id} #{pane_id}")


def clients():
    rows = tm("list-clients", "-F", "#{client_tty} #{session_id} #{window_id} #{pane_id}")
    return dict(row.split(" ", 1) for row in rows.splitlines())


# Each reply comes from the process itself, independent of wrapper PIDs and terminal echo.
Path("agent.sh").write_text("""#!/bin/sh
tag=${PWD##*/}
echo "$$" >> "$ACA_HOME/$tag.starts"
echo "ready-$tag-$$"
while IFS= read -r request; do
    echo "reply-$tag-$$-$request"
done
""")
print(run("tmux", "-V"), "python", sys.version.split()[0])
ids, panes, places, starts = {}, {}, {}, {}
titles = {"A": "probeA", "B": "probeBpair", "C": "probeCpair"}
for tag, title in titles.items():
    project = Path.cwd() / "proj" / tag
    project.mkdir()
    ids[tag] = run(aca, "new", "fake", project, "-t", title)
    pane = panes[tag] = json.loads(run(aca, "show", ids[tag], "--json"))["pane"]
    places[tag] = place(pane)
    log = Path(tag + ".starts")
    wait(lambda: log.read_text() if log.exists() else "", str.strip)
    starts[tag] = int(log.read_text())
    wait(lambda: screen(pane), lambda s: f"ready-{tag}-{starts[tag]}" in s)
assert len(set(starts.values())) == len(set(places.values())) == 3
print("agents", starts, places)

terms, ttys = {}, {}


def attach(tag):
    command = shlex.join(["env", "-u", "TMUX", "-u", "TMUX_PANE", aca, "attach", ids[tag]])
    term = terminal("new-session", "-d", "-P", "-F", "#{pane_id}", "-x", "160", "-y", "40",
                    command + '; echo "attach-exit=$?"; exec sleep 180')
    tty = terminal("display-message", "-p", "-t", term, "#{pane_tty}")
    terms[tag], ttys[tag] = term, tty
    wait(clients, lambda c: c.get(tty) == places[tag])
    wait(lambda: terminal("capture-pane", "-p", "-t", term),
         lambda s: f"ready-{tag}-{starts[tag]}" in s and "attach-exit=" not in s)
    print("attach live", tag, places[tag])


def detach(tag):
    assert "attach-exit=" not in terminal("capture-pane", "-p", "-t", terms[tag])
    tty = ttys.pop(tag)
    tm("detach-client", "-t", tty)
    wait(lambda: terminal("capture-pane", "-p", "-t", terms[tag]), lambda s: "attach-exit=0" in s)
    assert tty not in clients()
    print("detach", tag, "attach-exit=0")


def windows():
    return sorted(tm("list-windows", "-a", "-F", "#{session_id} #{window_id}").splitlines())


step = 0


def focused(actual, target, terminals):
    return actual == {tty: places[target if key == "A" else "B"] for key, tty in terminals.items()}


def check(target):
    global step
    step += 1
    actual = clients()
    assert focused(actual, target, ttys), (step, target, actual)
    assert windows() == baseline
    for tag, pane in panes.items():
        assert Path(tag + ".starts").read_text().splitlines() == [str(starts[tag])]
        tm("send-keys", "-t", pane, f"ping{step}", "Enter")
        wait(lambda: screen(pane), lambda s: f"reply-{tag}-{starts[tag]}-ping{step}" in s)
    actual = clients()
    assert focused(actual, target, ttys), (step, target, actual)


def switch(tag):
    run(aca, "attach", ids[tag], "--client", ttys["A"])


attach("A")
attach("B")
assert ttys["A"] != ttys["B"]
baseline = windows()
assert len(baseline) == 3
check("A")
actual = clients()
assert focused(actual, "A", ttys)
assert not focused(actual, "A", {"A": ttys["B"], "B": ttys["A"]}), "swapped PTYs accepted"
if case == "v1-detach":
    detach("A")
    check("A")
    detach("B")
    check("A")
    attach("A")
    check("A")
    attach("B")
    check("A")
    print("zero clients and reattach: same PIDs, one start each", starts)
    sys.exit()

# Synthetic overview in a non-default window running the real ACA list.
tm("new-session", "-d", "-s", "desk", "-x", "160", "-y", "40", "sleep 180")
desk = tm("new-window", "-t", "desk:", "-P", "-F", "#{pane_id}", shlex.join([aca, "ui"]))
places["desk"] = place(desk)
baseline = windows()
assert len(baseline) == 5


def selection(s):
    if "/ pair" not in s or "/ pair▏" in s or titles["A"] in s:
        return None
    if not all(titles[k] in s for k in "BC"):
        return None
    marked = [k for k in "BC" if any(titles[k] in line.partition("▌")[2] for line in s.splitlines())]
    return marked[0] if len(marked) == 1 else None


def enter_filter(send, pane, keyword):
    # The first frame can appear during the UI's 800 ms startup quiet period.
    time.sleep(1)
    send("send-keys", "-t", pane, "/")
    time.sleep(.2)
    send("send-keys", "-t", pane, keyword)
    time.sleep(.2)
    send("send-keys", "-t", pane, "Enter")


wait(lambda: screen(desk), lambda s: all(title in s for title in titles.values()))
enter_filter(tm, desk, "pair")
selected = selection(wait(lambda: screen(desk), selection))
for lap in range(10):
    for tag in ("A", "B", "C", "desk"):
        if tag == "desk":
            # Primitive only: the overview has no ACA registration.
            tm("switch-client", "-c", ttys["A"], "-t", places[tag].split()[0])
        else:
            switch(tag)
        check(tag)
    wait(lambda: screen(desk), lambda s: selection(s) == selected)
    print(lap + 1, list(clients().values()), "pair", selected)

# No inter-command waits during the burst.
for tag in "CABAC":
    switch(tag)
check("C")
print("burst CABAC -> C/B")

# A vanished registered target must not move either client.
gone = Path.cwd() / "proj" / "D"
gone.mkdir()
lost = run(aca, "new", "fake", gone, "-t", "probeD")
lost_pane = json.loads(run(aca, "show", lost, "--json"))["pane"]
wait(lambda: screen(lost_pane), lambda s: "ready-D-" in s)
tm("kill-session", "-t", place(lost_pane).split()[0])
failure = subprocess.run([aca, "attach", lost, "--client", ttys["A"]], capture_output=True, text=True, timeout=10)
assert failure.returncode != 0 and "isn't running" in failure.stderr, failure
check("C")
print("lost target", failure.returncode, failure.stderr.strip())

# The popup is a tmux primitive. Following and returning are ACA actions.
switch("A")
check("A")
popup = shlex.join([aca, "ui", "--client", ttys["A"], "--follow"])
tm("bind-key", "-n", "F8", "display-popup", "-w", "100", "-h", "32", "-E", popup)
terminal("send-keys", "-t", terms["A"], "F8")


def view():
    return terminal("capture-pane", "-p", "-t", terms["A"])


wait(view, lambda s: "probeB" in s and "probeC" in s)
enter_filter(terminal, terms["A"], "probeB")
wait(clients, lambda c: focused(c, "B", ttys))
check("B")
wait(view, lambda s: "/ probeB" in s and titles["B"] in s and titles["C"] not in s)
terminal("send-keys", "-t", terms["A"], "Escape")
wait(view, lambda s: "probeC" in s)
terminal("send-keys", "-t", terms["A"], "Escape")
wait(view, lambda s: titles["B"] not in s and "reply-A-" in s)
check("A")
print("popup follow B, Esc back to A")
