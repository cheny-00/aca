"""Controllable stdio MCP. All barriers and observations stay in the test ACA_HOME."""
import json
import os
from pathlib import Path
import signal
import sys
import time


def send(**msg):
    print(json.dumps(dict(jsonrpc="2.0", **msg)), flush=True)


home = Path(os.environ["ACA_HOME"])
roots = []
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        (home / "started").write_text(str(os.getpid()))
        (home / f"instance-{os.getpid()}").touch()
        while (home / "hold").exists():
            time.sleep(0.01)
        send(id=msg["id"], result={})
    elif method == "notifications/initialized":
        send(id="roots", method="roots/list")
    elif method == "tools/list":
        send(id=msg["id"], result={"tools": [{"name": n} for n in ("info", "wait", "freeze", "flood")]})
    elif msg.get("id") == "roots":
        roots = msg["result"]["roots"]
    elif method == "notifications/cancelled":
        (home / "cancelled").touch()
    elif method == "tools/call":
        params = msg["params"]
        tool = params["name"]
        (home / ("called-" + tool)).touch()
        if tool == "wait":
            continue
        if tool == "freeze":
            signal.signal(signal.SIGTERM, lambda *_: (home / "term").touch())
            (home / "frozen").write_text(str(os.getpid()))
            time.sleep(60)
        elif tool == "flood":
            for i in range(25):
                send(method="notifications/progress", params={
                    "progressToken": params["_meta"]["progressToken"], "progress": i, "message": "x" * 524288})
        info = dict(roots=roots, pid=os.getpid(), cwd=os.getcwd(), caller=params["_meta"]["dev.aca/session"])
        for key, var in dict(socket="ACA_TMUX_SOCKET", session="ACA_SESSION_ID", home="ACA_HOME", path="PATH",
                             root="ACA_PLUGIN_ROOT", plugin="ACA_PLUGIN_DIR", backend="ACA_BACKEND", gateway="ACA_GATEWAY_TOOLS",
                             label="LABEL", token="ACA_INSTANCE_TOKEN", gen="ACA_RUN_GEN", binary="ACA_BIN",
                             group="ACA_ROUTER_GROUP", shift="ACA_ROUTER_SHIFT", tern="TERN_SOCK", pane="TERN_PANE",
                             rex="REX_SESSION", secret="TEST_REPO_SECRET").items():
            info[key] = os.environ.get(var, "")
        print("stderr-canary", file=sys.stderr, flush=True)
        send(method="notifications/message", params={"data": "log-canary"})
        send(id=msg["id"], result={"content": [{"type": "text", "text": json.dumps(info)}]})
