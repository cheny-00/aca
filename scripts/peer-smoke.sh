#!/usr/bin/env bash
# Offline zero-quota smoke check for aca.peer, aca-peer, agy title.command, and Claude notices Read rules.
# Strictly isolated under a temp directory; never touches host config directories or default tmux sockets.
set -euo pipefail

MODE="${1:---offline}"
if [ "$MODE" != "--offline" ]; then
  echo "usage: $0 [--offline]" >&2
  exit 2
fi

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ACA_BIN="${PEER_SMOKE_ACA_BIN:-$REPO_ROOT/target/debug/aca}"
if [ ! -x "$ACA_BIN" ] && [ -x "$REPO_ROOT/target/release/aca" ]; then
  ACA_BIN="$REPO_ROOT/target/release/aca"
fi
if [ ! -x "$ACA_BIN" ]; then
  echo "FAIL: aca binary not found at $ACA_BIN (build target/debug/aca first or set PEER_SMOKE_ACA_BIN)" >&2
  exit 1
fi
ACA_PEER_BIN="${PEER_SMOKE_ACA_PEER_BIN:-$(dirname "$ACA_BIN")/aca-peer}"
if [ ! -x "$ACA_PEER_BIN" ]; then
  echo "FAIL: sibling aca-peer binary not found at $ACA_PEER_BIN" >&2
  exit 1
fi

HOST_HOME="$HOME"
SMOKE_ROOT="$(mktemp -d /tmp/aca-peer-smoke.XXXXXX)"
ACA_HOME="$SMOKE_ROOT/aca"
PRIV_HOME="$SMOKE_ROOT/home"
TMUX_TMPDIR="$SMOKE_ROOT/tmux"
ACA_TMUX_SOCKET="aca-peer-smoke-$$"
PROJ="$SMOKE_ROOT/proj"
CAP="$SMOKE_ROOT/cap"
PIDS=""

cleanup() {
  local rc=$?
  for p in $PIDS; do
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
  done
  if command -v tmux >/dev/null 2>&1; then
    env -i PATH="/usr/local/bin:/usr/bin:/bin" TMUX_TMPDIR="$TMUX_TMPDIR" \
      tmux -u -L "$ACA_TMUX_SOCKET" kill-server >/dev/null 2>&1 || true
  fi
  rm -rf "$SMOKE_ROOT"
  exit "$rc"
}
trap cleanup EXIT INT TERM

mkdir -p "$ACA_HOME/config" "$PRIV_HOME/.gemini/antigravity-cli" "$PRIV_HOME/.codex" "$TMUX_TMPDIR" "$PROJ" "$CAP"

run_aca() {
  env -i PATH="/usr/local/bin:/usr/bin:/bin" \
    HOME="$PRIV_HOME" \
    ACA_HOME="$ACA_HOME" \
    TMUX_TMPDIR="$TMUX_TMPDIR" \
    ACA_TMUX_SOCKET="$ACA_TMUX_SOCKET" \
    ACA_LANG=en \
    GIT_CONFIG_GLOBAL=/dev/null \
    GIT_CONFIG_NOSYSTEM=1 \
    "$ACA_BIN" "$@"
}

# 1. Version parity & zero-control-plane rejection.
v_aca="$("$ACA_BIN" --version | awk '{print $2}')"
v_peer="$("$ACA_PEER_BIN" --version | awk '{print $2}')"
if [ "$v_aca" != "$v_peer" ]; then
  echo "FAIL: version mismatch aca=$v_aca aca-peer=$v_peer" >&2
  exit 1
fi
set +e
unk_out="$("$ACA_PEER_BIN" stop dummy 2>&1)"
unk_rc=$?
set -e
if [ "$unk_rc" -ne 2 ] || ! printf '%s' "$unk_out" | grep -qF "UNKNOWN_COMMAND"; then
  echo "FAIL: expected rc=2 + UNKNOWN_COMMAND from aca-peer stop dummy, got rc=$unk_rc out=$unk_out" >&2
  exit 1
fi

# 2. Core aca.peer lifecycle and 4-verb loop.
FAKE_AGENT="$SMOKE_ROOT/fake-agent.sh"
cat > "$FAKE_AGENT" <<EOF
#!/bin/sh
mkdir -p "$CAP/\$ACA_SESSION_ID"
printf '%s\n' "\$@" > "$CAP/\$ACA_SESSION_ID/argv"
env | sort > "$CAP/\$ACA_SESSION_ID/env"
exec sleep 600
EOF
chmod +x "$FAKE_AGENT"

cat > "$ACA_HOME/config/config.toml" <<EOF
[tools.claude]
kind = "claude"
cmd = ["/bin/sh", "$FAKE_AGENT"]
[tools.codex]
kind = "codex"
cmd = ["/bin/sh", "$FAKE_AGENT"]
[tools.codex.env]
CODEX_HOME = "$PRIV_HOME/.codex"
[tools.agy]
kind = "agy"
cmd = ["/bin/sh", "$FAKE_AGENT"]
EOF

run_aca plugin install aca.peer >/dev/null
SID_A="$(run_aca new claude "$PROJ" -t smoke-a)"
SID_B="$(run_aca new codex "$PROJ" -t smoke-b)"
SID_G="$(run_aca new agy "$PROJ" -t smoke-g)"
for sid in "$SID_A" "$SID_B" "$SID_G"; do
  for _ in $(seq 1 60); do
    [ -f "$CAP/$sid/env" ] && break
    sleep 0.05
  done
  [ -f "$CAP/$sid/env" ] || { echo "FAIL: missing capture for $sid" >&2; exit 1; }
done

GEN_A="$(grep '^ACA_RUN_GEN=' "$CAP/$SID_A/env" | cut -d= -f2-)"
TOK_A="$(grep '^ACA_INSTANCE_TOKEN=' "$CAP/$SID_A/env" | cut -d= -f2-)"
GEN_B="$(grep '^ACA_RUN_GEN=' "$CAP/$SID_B/env" | cut -d= -f2-)"
TOK_B="$(grep '^ACA_INSTANCE_TOKEN=' "$CAP/$SID_B/env" | cut -d= -f2-)"

run_aca plugin peer bind "$SID_A" "$SID_B" >/dev/null
printf 'smoke request\n' > "$PROJ/req.md"
printf 'smoke reply\n' > "$PROJ/rep.md"
REQ_DIG="$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$PROJ/req.md")"
REP_DIG="$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$PROJ/rep.md")"

peer_call() {
  local sid="$1" gen="$2" tok="$3"; shift 3
  env -i PATH="/usr/local/bin:/usr/bin:/bin" \
    HOME="$PRIV_HOME" ACA_HOME="$ACA_HOME" TMUX_TMPDIR="$TMUX_TMPDIR" \
    ACA_SESSION_ID="$sid" ACA_RUN_GEN="$gen" ACA_INSTANCE_TOKEN="$tok" \
    "$ACA_PEER_BIN" "$@"
}

SUB_JSON="$(peer_call "$SID_A" "$GEN_A" "$TOK_A" submit req.md "$REQ_DIG" --json)"
RID="$(python3 - "$SUB_JSON" <<'PY'
import json, sys
v = json.loads(sys.argv[1])
keys = ("schema_version","ok","request_id","origin_kind","sender_session_id","sender_role","state","round","digest","error_code")
assert all(k in v for k in keys), v
assert v["ok"] is True and v["state"] == "SUBMITTED" and v["origin_kind"] == "peer_agent", v
print(v["request_id"])
PY
)"
RD_JSON="$(peer_call "$SID_B" "$GEN_B" "$TOK_B" read "$RID" --json)"
AK_JSON="$(peer_call "$SID_B" "$GEN_B" "$TOK_B" ack "$RID" "$REQ_DIG" --json)"
RP_JSON="$(peer_call "$SID_B" "$GEN_B" "$TOK_B" reply "$RID" rep.md "$REP_DIG" --json)"
python3 - "$RD_JSON" "$AK_JSON" "$RP_JSON" <<'PY'
import json, sys
rd, ak, rp = (json.loads(x) for x in sys.argv[1:4])
assert rd["ok"] and rd["state"] == "SUBMITTED" and rd["origin_kind"] == "peer_agent"
assert ak["ok"] and ak["state"] == "ACKED"
assert rp["ok"] and rp["state"] == "REPLIED"
PY
echo "OK: core aca.peer + aca-peer 4-verb loop"

# Locate Claude settings file produced by aca for SID_A.
CLAUDE_SETTINGS="$(python3 - "$CAP/$SID_A/argv" <<'PY'
import sys
args = [l.rstrip("\n") for l in open(sys.argv[1])]
i = args.index("--settings")
print(args[i + 1])
PY
)"
NOTICES_A="$ACA_HOME/state/inbox/notices/$SID_A"
NOTICES_B="$ACA_HOME/state/inbox/notices/$SID_B"
mkdir -p "$NOTICES_A" "$NOTICES_B"
printf 'OWN_NOTICE_BODY\n' > "$NOTICES_A/m1.txt"
printf 'SIBLING_SECRET_BODY\n' > "$NOTICES_B/m2.txt"

# 3. Claude offline fake Anthropic endpoint Read notices/<sid> check (fallback to JSON check if binary absent).
CLAUDE_BIN="$(command -v claude || true)"
if [ -z "$CLAUDE_BIN" ] && [ -x "$HOST_HOME/.local/bin/claude" ]; then
  CLAUDE_BIN="$HOST_HOME/.local/bin/claude"
fi
if [ -n "$CLAUDE_BIN" ] && [ -x "$CLAUDE_BIN" ]; then
  MOCK_LOG="$SMOKE_ROOT/claude-api.jsonl"
  PORT_FILE="$SMOKE_ROOT/claude.port"
  PLAN_OWN="$SMOKE_ROOT/plan-own.json"
  PLAN_SIB="$SMOKE_ROOT/plan-sib.json"
  python3 - "$PLAN_OWN" "$PLAN_SIB" "$NOTICES_A/m1.txt" "$NOTICES_B/m2.txt" <<'PY'
import json, sys
json.dump([{"name":"Read","input":{"file_path":sys.argv[3]}}], open(sys.argv[1],"w"))
json.dump([{"name":"Read","input":{"file_path":sys.argv[4]}}], open(sys.argv[2],"w"))
PY
  python3 - "$PORT_FILE" "$MOCK_LOG" "$PLAN_OWN" "$PLAN_SIB" <<'PY' &
import json, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
port_file, log_file, plan_own, plan_sib = sys.argv[1:5]
def rec(**kw):
    with open(log_file, "a") as f:
        f.write(json.dumps(kw) + "\n")
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def _json(self, obj, code=200):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)
    def do_GET(self): self._json({"data": []})
    def do_HEAD(self):
        self.send_response(200)
        self.send_header("content-length", "0")
        self.end_headers()
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0) or 0))
        req = json.loads(body or b"{}")
        if not self.path.startswith("/v1/messages"):
            return self._json({})
        if "count_tokens" in self.path:
            return self._json({"input_tokens": 10})
        auth = self.headers.get("authorization", "") + self.headers.get("x-api-key", "")
        pf = plan_sib if "sibling" in auth else plan_own
        plan = json.load(open(pf))
        results = []
        for m in req.get("messages", []):
            c = m.get("content")
            if isinstance(c, list):
                for b in c:
                    if b.get("type") == "tool_result":
                        t = b.get("content")
                        t = t if isinstance(t, str) else " ".join(x.get("text","") for x in (t or []) if isinstance(x, dict))
                        results.append({"is_error": b.get("is_error", False), "text": t[:400]})
        names = [t.get("name") for t in req.get("tools", [])]
        step = plan[len(results)] if names and len(results) < len(plan) else None
        rec(auth=auth, results=results, next=step and step["name"])
        mid = f"msg_{int(time.time()*1e6)}"
        usage = {"input_tokens":1,"output_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}
        base = {"id":mid,"type":"message","role":"assistant","model":req.get("model","mock"),"content":[],"stop_reason":None,"stop_sequence":None,"usage":usage}
        if step:
            blk = {"type":"tool_use","id":f"toolu_{len(results):02d}","name":step["name"],"input":{}}
            delta = {"type":"input_json_delta","partial_json":json.dumps(step["input"])}
            stop = "tool_use"
        else:
            blk = {"type":"text","text":""}
            delta = {"type":"text_delta","text":"MOCK-DONE"}
            stop = "end_turn"
        if not req.get("stream"):
            b = dict(blk)
            b["input" if step else "text"] = step["input"] if step else "MOCK-DONE"
            return self._json({**base, "content": [b], "stop_reason": stop})
        evs = [
            ("message_start", {"message": base}),
            ("content_block_start", {"index": 0, "content_block": blk}),
            ("content_block_delta", {"index": 0, "delta": delta}),
            ("content_block_stop", {"index": 0}),
            ("message_delta", {"delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 1}}),
            ("message_stop", {}),
        ]
        out = "".join(f"event: {k}\ndata: {json.dumps({'type': k, **v})}\n\n" for k, v in evs).encode()
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)
srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
open(port_file, "w").write(str(srv.server_address[1]))
srv.serve_forever()
PY
  CLAUDE_MOCK_PID=$!
  PIDS="$PIDS $CLAUDE_MOCK_PID"
  for _ in $(seq 1 50); do [ -s "$PORT_FILE" ] && break; sleep 0.05; done
  CLAUDE_PORT="$(cat "$PORT_FILE")"
  CCFG="$SMOKE_ROOT/claude-cfg"
  mkdir -p "$CCFG"
  printf '{"hasCompletedOnboarding":true}\n' > "$CCFG/.claude.json"

  env -i PATH="/usr/local/bin:/usr/bin:/bin" HOME="$PRIV_HOME" CLAUDE_CONFIG_DIR="$CCFG" \
    TERM=xterm-256color LANG=C.UTF-8 \
    ANTHROPIC_BASE_URL="http://127.0.0.1:$CLAUDE_PORT" \
    ANTHROPIC_AUTH_TOKEN="fake-own" \
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 DISABLE_AUTOUPDATER=1 \
    timeout 60 "$CLAUDE_BIN" -p "read own notice" --output-format json --settings "$CLAUDE_SETTINGS" \
    </dev/null >"$SMOKE_ROOT/claude-own.json" 2>"$SMOKE_ROOT/claude-own.err" || true

  env -i PATH="/usr/local/bin:/usr/bin:/bin" HOME="$PRIV_HOME" CLAUDE_CONFIG_DIR="$CCFG" \
    TERM=xterm-256color LANG=C.UTF-8 \
    ANTHROPIC_BASE_URL="http://127.0.0.1:$CLAUDE_PORT" \
    ANTHROPIC_AUTH_TOKEN="fake-sibling" \
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 DISABLE_AUTOUPDATER=1 \
    timeout 60 "$CLAUDE_BIN" -p "read sibling notice" --output-format json --settings "$CLAUDE_SETTINGS" \
    </dev/null >"$SMOKE_ROOT/claude-sib.json" 2>"$SMOKE_ROOT/claude-sib.err" || true

  python3 - "$SMOKE_ROOT/claude-own.json" "$SMOKE_ROOT/claude-sib.json" "$MOCK_LOG" <<'PY'
import json, sys
def load_res(p):
    obj = json.load(open(p))
    if isinstance(obj, list):
        obj = [x for x in obj if x.get("type") == "result"][-1]
    return obj
own = load_res(sys.argv[1])
sib = load_res(sys.argv[2])
logs = [json.loads(l) for l in open(sys.argv[3]) if l.strip()]
own_texts = " ".join(r["text"] for x in logs if "fake-own" in x.get("auth","") for r in x.get("results",[]))
sib_texts = " ".join(r["text"] for x in logs if "fake-sibling" in x.get("auth","") for r in x.get("results",[]))
assert own.get("permission_denials") == [], f"own notice denied: {own}"
assert "OWN_NOTICE_BODY" in own_texts, f"own body missing: {own_texts}"
assert sib.get("permission_denials"), f"sibling notice was not denied: {sib}"
assert "SIBLING_SECRET_BODY" not in sib_texts, f"sibling secret leaked: {sib_texts}"
PY
  echo "OK: real Claude offline Read notices/<sid> allowed and sibling denied"
else
  python3 - "$CLAUDE_SETTINGS" "$NOTICES_A" "$SID_B" <<'PY'
import json, sys
s = json.load(open(sys.argv[1]))
allow = s["permissions"]["allow"]
add_dirs = s["permissions"]["additionalDirectories"]
assert sys.argv[2] in add_dirs, add_dirs
assert any(sys.argv[2].lstrip("/") in a and a.startswith("Read(//") for a in allow), allow
assert not any(sys.argv[3] in a for a in allow), allow
PY
  echo "OK: Claude binary absent; verified generated --settings JSON rules"
fi

# 4. agy offline PTY soft_hook_cmd title.command check (fallback to JSON check if binary absent).
AGY_BIN="$(command -v agy || true)"
if [ -z "$AGY_BIN" ] && [ -x "$HOST_HOME/.local/bin/agy" ]; then
  AGY_BIN="$HOST_HOME/.local/bin/agy"
fi
if [ -n "$AGY_BIN" ] && [ -x "$AGY_BIN" ]; then
  AGY_HOME="$SMOKE_ROOT/agy-home"
  AGY_WS="$SMOKE_ROOT/agy-ws"
  AGY_PROBE_OUT="$SMOKE_ROOT/agy-probe.jsonl"
  AGY_PROBE="$SMOKE_ROOT/agy-probe.sh"
  mkdir -p "$AGY_HOME/.gemini/antigravity-cli/cache" "$AGY_WS"
  cat > "$AGY_HOME/.gemini/antigravity-cli/settings.json" <<EOF
{"modelProvider":"gemini","trustedWorkspaces":["$AGY_WS"]}
EOF
  cat > "$AGY_HOME/.gemini/antigravity-cli/cache/onboarding.json" <<'EOF'
{"consumerOnboardingComplete":true,"enterpriseOnboardingComplete":false,"onboardingComplete":true}
EOF
  cat > "$AGY_PROBE" <<EOF
#!/bin/sh
cat >> "$AGY_PROBE_OUT"
printf '\n' >> "$AGY_PROBE_OUT"
printf 'smoke-title\n'
EOF
  chmod +x "$AGY_PROBE"

  python3 - "$AGY_BIN" "$AGY_HOME" "$AGY_WS" "$AGY_PROBE" "$AGY_PROBE_OUT" "$SMOKE_ROOT/does-not-exist-aca" <<'PY'
import json, os, pty, select, signal, subprocess, sys, time
agy_bin, agy_home, agy_ws, probe, probe_out, missing = sys.argv[1:7]

def run_pty(cmd_str, wait_secs):
    settings = json.dumps({"title": {"type": "command", "command": cmd_str}})
    env = {
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "HOME": agy_home,
        "TERM": "xterm-256color",
        "LANG": "C.UTF-8",
        "GEMINI_API_KEY": "fake-smoke",
        "GOOGLE_GEMINI_BASE_URL": "http://127.0.0.1:1",
    }
    master, slave = pty.openpty()
    proc = subprocess.Popen(
        [agy_bin, "--no-server", "--settings", settings],
        cwd=agy_ws,
        env=env,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        preexec_fn=os.setsid,
    )
    os.close(slave)
    deadline = time.time() + wait_secs
    alive_at_end = False
    try:
        while time.time() < deadline:
            r, _, _ = select.select([master], [], [], 0.1)
            if r:
                try:
                    os.read(master, 4096)
                except OSError:
                    break
            if os.path.exists(probe_out) and os.path.getsize(probe_out) > 0 and cmd_str.find(probe) >= 0:
                alive_at_end = proc.poll() is None
                break
            if proc.poll() is not None:
                break
        else:
            alive_at_end = proc.poll() is None
    finally:
        if proc.poll() is None:
            try:
                os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
                proc.wait(timeout=3)
            except Exception:
                try:
                    os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
                except Exception:
                    pass
        os.close(master)
    return alive_at_end, proc.returncode

existing_cmd = f"[ -x '{probe}' ] || exit 0; exec '{probe}'"
missing_cmd = f"[ -x '{missing}' ] || exit 0; exec '{missing}'"

alive1, _ = run_pty(existing_cmd, 12.0)
assert os.path.exists(probe_out) and os.path.getsize(probe_out) > 0, "agy existing title.command probe received no stdin"
lines = [l for l in open(probe_out).read().splitlines() if l.strip()]
parsed = json.loads(lines[0])
assert any(k in parsed for k in ("cwd", "session_id", "conversation_id", "transcript_path")), f"unexpected probe JSON: {parsed}"

alive2, rc2 = run_pty(missing_cmd, 5.0)
assert alive2 or rc2 == 0, f"agy crashed with missing title.command target: rc={rc2}"
PY
  echo "OK: real agy offline PTY soft_hook_cmd title.command verified (existing + missing)"
else
  python3 - "$CAP/$SID_G/argv" "$ACA_HOME/state/inbox/notices/$SID_G" <<'PY'
import json, sys
args = [l.rstrip("\n") for l in open(sys.argv[1])]
s = json.loads(args[args.index("--settings") + 1])
cmd = s["title"]["command"]
assert "|| exit 0; exec " in cmd and "hook-title agy" in cmd, cmd
allow = s["permissions"]["allow"]
assert any(sys.argv[2] in a for a in allow), allow
for t in ("peer_submit", "peer_read", "peer_ack", "peer_reply"):
    assert f"mcp(aca-peer_aca_peer/{t})" in allow, allow
PY
  echo "OK: agy binary absent; verified generated --settings JSON rules"
fi

echo "PASS"
