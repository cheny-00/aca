"""Small MCP with observable launches, mutable schemas and a call barrier."""
import json
import os
from pathlib import Path
import sys
import time

home = Path(os.environ["ACA_HOME"])
server = sys.argv[1]
assert "ACA_GATEWAY_IDLE_UNIT_MS" not in os.environ


def setting(key, default):
    path = home / key
    return path.read_text() if path.exists() else default


def record(key, value):
    with (home / f"{server}-{key}").open("a") as f:
        print(value, file=f)


def send(**fields):
    print(json.dumps(dict(jsonrpc="2.0", **fields)), flush=True)


record("starts", os.getpid())
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        send(id=msg["id"], result={"protocolVersion": setting("protocol", "2025-06-18")})
    elif method == "tools/list":
        cursor = msg["params"].get("cursor")
        record("pages", cursor)
        result = {"tools": [{"name": "run", "description": setting("schema", "first")}]}
        if server == "cycle":
            result["nextCursor"] = "a" if cursor != "a" else "b"
        elif server == "endless":
            result["nextCursor"] = str(int(cursor or "0") + 1)
        elif server == "oversize":
            result["tools"] *= 10001
        elif server in ("missing", "invalid", "error", "pages"):
            if not cursor:
                result["nextCursor"] = "next"
            elif server == "error":
                send(id=msg["id"], error={"code": -1}, result={"tools": []})
                continue
            elif server == "pages":
                result = {"tools": [{"name": "more"}]}
            else:
                result = {} if server == "missing" else {"tools": "invalid"}
        elif server == "clash":
            result["tools"].append({"name": "sub__run"})
        send(id=msg["id"], result=result)
    elif method == "tools/call":
        record("calls", msg["params"]["name"])
        while (home / "hold").exists():
            time.sleep(0.01)
        send(id=msg["id"], result={"content": [{"type": "text", "text": server}]})
        if (home / "refresh").exists():
            send(method="notifications/tools/list_changed")
    elif method == "notifications/cancelled":
        record("cancel", msg["params"]["requestId"])
