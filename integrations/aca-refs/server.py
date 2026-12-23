"""Standalone stdio MCP for two read-only aca CLI operations. Python 3, standard library only."""
import json
import os
from pathlib import Path
import subprocess
import sys


LANG = "zh" if os.getenv("ACA_LANG", "").strip().lower().startswith("zh") else "en"
TEXT = json.loads(Path(__file__).with_name(LANG + ".json").read_text(encoding="utf-8"))
PROTOCOLS = ("2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25")
OUTPUT_LIMIT = 1024 * 1024
REQUIRED = {"find_sessions": "query", "read_ref": "id"}
FIELDS = {
    "find_sessions": {"query": str, "group": str},
    "read_ref": {"id": str, "turns": str, "first": int, "search": str, "files": bool, "summary": str, "last": bool},
}


def schema(name, fields):
    types = {str: "string", int: "integer", bool: "boolean"}
    return {
        "name": name, "description": TEXT[name], "annotations": {"readOnlyHint": True},
        "inputSchema": {
            "type": "object", "required": [REQUIRED[name]], "additionalProperties": False,
            "properties": {k: {"type": types[t]} for k, t in fields.items()},
        },
    }


def arguments(name, args):
    fields = FIELDS.get(name) if isinstance(name, str) else None
    if not fields or not isinstance(args, dict) or REQUIRED[name] not in args:
        raise ValueError
    for key, value in args.items():
        if type(value) is not fields.get(key):
            raise ValueError
        if isinstance(value, str) and (not value.strip() or "\0" in value):
            raise ValueError
        if key in ("query", "group", "id") and value.startswith("-"):
            raise ValueError
    if name == "find_sessions":
        cmd = ["history", "search", "--all", "--brief", "--json", "-n", "12", args["query"]]
        return cmd + (["--group", args["group"]] if "group" in args else [])

    cmd = ["output", args["id"]]
    modes = [k for k, v in args.items() if k != "id" and v is not False]
    if not modes:
        return cmd + ["--recent"]
    if len(modes) != 1:
        raise ValueError
    mode = modes[0]
    if mode == "last":
        return cmd
    if mode == "files":
        return cmd + ["--files"]
    cmd += ["--" + mode, str(args[mode])]
    return cmd + (["--fold-summaries"] if mode in ("first", "turns") else [])


def call(params):
    def result(text, error=True):
        return {"content": [{"type": "text", "text": text}], "isError": error}

    # Only trust the process environment for caller scope. Never run an unscoped CLI as owner.
    if not os.getenv("ACA_SESSION_ID", "").strip():
        return result(TEXT["session"])
    try:
        argv = arguments(params.get("name"), params.get("arguments"))
        proc = subprocess.run([os.getenv("ACA_BIN") or "aca", *argv], stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=30)
    except ValueError:
        return result(TEXT["invalid"])
    except subprocess.TimeoutExpired:
        return result(TEXT["timeout"])
    except OSError:
        return result(TEXT["failed"])
    if max(len(proc.stdout), len(proc.stderr)) > OUTPUT_LIMIT:
        return result(TEXT["large"])
    if proc.returncode:
        return result(proc.stderr.decode("utf-8", "replace").strip() or TEXT["failed"])
    return result(proc.stdout.decode("utf-8", "replace"), False)


def reply(message):
    if not isinstance(message, dict) or message.get("jsonrpc") != "2.0":
        return {"error": {"code": -32600, "message": TEXT["request"]}}
    if "id" not in message:
        return None
    method = message.get("method")
    params = message.get("params", {})
    if not isinstance(params, dict):
        return {"error": {"code": -32602, "message": TEXT["invalid"]}}
    if method == "initialize":
        version = params.get("protocolVersion")
        return {"result": {
            "protocolVersion": version if version in PROTOCOLS else PROTOCOLS[-1],
            "serverInfo": {"name": "aca-refs", "version": "0.1.0"},
            "capabilities": {"tools": {"listChanged": False}},
        }}
    if method == "ping":
        return {"result": {}}
    if method == "tools/list":
        return {"result": {"tools": [schema(k, v) for k, v in FIELDS.items()]}}
    if method == "tools/call":
        return {"result": call(params)}
    return {"error": {"code": -32601, "message": TEXT["method"]}}


if __name__ == "__main__":
    for line in sys.stdin.buffer:
        if not line.strip():
            continue
        try:
            msg = json.loads(line)
            response = reply(msg)
        except (ValueError, RecursionError):
            msg = None
            response = {"error": {"code": -32700, "message": TEXT["parse"]}}
        if response is not None:
            request_id = msg.get("id") if isinstance(msg, dict) else None
            print(json.dumps({"jsonrpc": "2.0", "id": request_id, **response}), flush=True)
