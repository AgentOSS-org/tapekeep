#!/usr/bin/env bash

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"
# shellcheck source=tests/say-why.sh
source tests/say-why.sh
# why: these point Tapekeep at the developer's own sessions, whatever HOME says
unset CLAUDE_CONFIG_DIR CODEX_HOME XDG_DATA_HOME

if ! command -v cargo >/dev/null 2>&1; then
  if [[ "${REQUIRE_GATE_DEPS:-0}" == "1" ]]; then
    echo "FATAL: missing gate dependency: cargo (REQUIRE_GATE_DEPS=1)" >&2
    exit 2
  fi
  echo "SKIP: cargo not installed"
  exit 0
fi

CARGO_FLAGS=()
if [[ "${TAPEKEEP_OFFLINE:-0}" == "1" ]] || cargo metadata --offline --locked >/dev/null 2>&1; then
  CARGO_FLAGS+=(--offline)
fi

echo "[tapekeep-gate] running optional v16 static hygiene checks (cargo-deny, cargo-machete, oxlint)..."
if command -v cargo-deny >/dev/null 2>&1; then
  cargo-deny ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} check licenses bans sources
elif [[ "${REQUIRE_CARGO_DENY:-0}" == "1" ]]; then
  echo "FAIL: cargo-deny is missing (REQUIRE_CARGO_DENY=1)" >&2
  exit 1
fi
if command -v cargo-machete >/dev/null 2>&1; then
  cargo-machete "$REPO_ROOT"
elif [[ "${REQUIRE_CARGO_MACHETE:-0}" == "1" ]]; then
  echo "FAIL: cargo-machete is missing (REQUIRE_CARGO_MACHETE=1)" >&2
  exit 1
fi
if command -v oxlint >/dev/null 2>&1; then
  oxlint -D correctness --ignore-pattern 'dist/**' --ignore-pattern 'node_modules/**' "$REPO_ROOT/web"
fi

echo "[tapekeep-gate] running workspace unit and integration tests..."
cargo test --workspace ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"}

echo "[tapekeep-gate] building tapekeep and tapekeepd debug binaries for CLI smoke..."
cargo build ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} -p tapekeep-cli --bin tapekeep -p tapekeep-server --bin tapekeepd

TMP_DIR="$(mktemp -d)"
DAEMON_PID=""
UP_DAEMON_PID=""
WATCH_OTLP_PID=""
tapekeep_gate_cleanup() {
  for p in "$WATCH_OTLP_PID" "$UP_DAEMON_PID" "$DAEMON_PID"; do
    if [[ -n "$p" ]]; then
      kill -TERM "$p" 2>/dev/null || true
      wait "$p" 2>/dev/null || true
    fi
  done
  rm -rf "$TMP_DIR"
}
trap tapekeep_gate_cleanup EXIT
GATE_FILES="$TMP_DIR"

echo "[tapekeep-gate] preparing synthetic Claude Code, Cline, Pi, and Aider fixtures..."
FAKE_HOME="$TMP_DIR/home"
FAKE_KEY="sk-ant-api03-""abcdefghijklmnopqrstuvwxyz123456"
mkdir -p \
  "$FAKE_HOME/.claude/projects/demo-repo" \
  "$FAKE_HOME/.config/Code/User/globalStorage/saoudrizwan.claude-dev/tasks/task-99" \
  "$FAKE_HOME/.pi/agent/sessions/--demo--" \
  "$TMP_DIR/workspace/.git"

cat > "$FAKE_HOME/.claude/projects/demo-repo/session-1.jsonl" <<EOF
{"type":"user","uuid":"u1","timestamp":"2026-12-17T10:00:00Z","message":{"role":"user","content":"Check ANTHROPIC_API_KEY=${FAKE_KEY}"}}
EOF

cat > "$FAKE_HOME/.config/Code/User/globalStorage/saoudrizwan.claude-dev/tasks/task-99/api_conversation_history.json" <<'EOF'
[{"role":"user","content":[{"type":"text","text":"Audit spool retry timeout"}]}]
EOF

cat > "$FAKE_HOME/.pi/agent/sessions/--demo--/s1.jsonl" <<'EOF'
{"type":"session","id":"pi-smoke-1","timestamp":"2026-12-17T10:05:00Z"}
{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-17T10:05:01Z","message":{"role":"user","content":[{"type":"text","text":"Verify forked tree lineage"}]}}
EOF

cat > "$TMP_DIR/workspace/.git/config" <<'EOF'
[remote "origin"]
	url = https://github.com/acme/demo-aider.git
EOF
cat > "$TMP_DIR/workspace/.aider.chat.history.md" <<'EOF'
# aider chat started at 2026-12-17 10:10:00

#### Tighten spool backpressure

Adjusted spool limit cleanly.
EOF
# why: the Aider reader waits until a chat has not changed for 10 s
python3 -c 'import os, sys, time; os.utime(sys.argv[1], (time.time() - 60,) * 2)' "$TMP_DIR/workspace/.aider.chat.history.md"

echo "[tapekeep-gate] checking tapekeep discover & preview across all 4 harnesses..."
HOME="$FAKE_HOME" XDG_CONFIG_HOME="$FAKE_HOME/.config" XDG_STATE_HOME="$TMP_DIR/ro-state" \
  ./target/debug/tapekeep discover --workspace "$TMP_DIR/workspace" --json > "$TMP_DIR/discover.json"
python3 - "$TMP_DIR/discover.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1]))
harnesses = {d["harness"] for d in data["sources"]}
for want in ("claude-code", "cline", "pi", "aider"):
    assert want in harnesses, f"missing {want} in {harnesses}"
PY

HOME="$FAKE_HOME" XDG_CONFIG_HOME="$FAKE_HOME/.config" XDG_STATE_HOME="$TMP_DIR/ro-state" \
  ./target/debug/tapekeep preview --workspace "$TMP_DIR/workspace" --limit 4 > "$TMP_DIR/preview.txt"
if grep -q "$FAKE_KEY" "$TMP_DIR/preview.txt"; then
  echo "FAIL: raw secret appeared in tapekeep preview output" >&2
  exit 1
fi
grep -q "REDACTED:anthropic_key" "$TMP_DIR/preview.txt"

echo "[tapekeep-gate] checking tapekeep audit (zero-daemon local forensics)..."
HOME="$FAKE_HOME" XDG_CONFIG_HOME="$FAKE_HOME/.config" XDG_STATE_HOME="$TMP_DIR/ro-state" \
  ./target/debug/tapekeep audit --workspace "$TMP_DIR/workspace" > "$TMP_DIR/audit.txt"
if grep -q "$FAKE_KEY" "$TMP_DIR/audit.txt"; then
  echo "FAIL: raw secret appeared in tapekeep audit output" >&2
  exit 1
fi
grep -q "Token Forensics" "$TMP_DIR/audit.txt"
grep -q "anthropic_key=" "$TMP_DIR/audit.txt"
HOME="$FAKE_HOME" XDG_CONFIG_HOME="$FAKE_HOME/.config" XDG_STATE_HOME="$TMP_DIR/ro-state" \
  ./target/debug/tapekeep audit --workspace "$TMP_DIR/workspace" --share > "$TMP_DIR/audit-share.txt"
if grep -q "$FAKE_KEY" "$TMP_DIR/audit-share.txt"; then
  echo "FAIL: raw secret appeared in tapekeep audit --share output" >&2
  exit 1
fi
if grep -q "$TMP_DIR" "$TMP_DIR/audit-share.txt"; then
  echo "FAIL: local filesystem path leaked into tapekeep audit --share card" >&2
  exit 1
fi
grep -q "TAPEKEEP LOCAL AUDIT" "$TMP_DIR/audit-share.txt"
grep -q "anthropic_key=" "$TMP_DIR/audit-share.txt"
HOME="$FAKE_HOME" XDG_CONFIG_HOME="$FAKE_HOME/.config" XDG_STATE_HOME="$TMP_DIR/ro-state" \
  ./target/debug/tapekeep audit --workspace "$TMP_DIR/workspace" --json > "$TMP_DIR/audit.json"
python3 - "$TMP_DIR/audit.json" <<'PY'
import json, sys
rep = json.load(open(sys.argv[1]))
assert rep["sources_scanned"] >= 4, rep
assert rep["secret_exposure_total"] >= 1, rep
assert "anthropic_key" in rep["secrets_by_rule"], rep
PY

# why: a chat file that was just written may still grow, so its last reply waits 10 seconds
touch -d "1 hour ago" "$TMP_DIR/workspace/.aider.chat.history.md"

echo "[tapekeep-gate] running live CLI-to-daemon E2E (init -> watch --once -> status -> search -> export)..."
./target/debug/tapekeepd --db "$TMP_DIR/archive.db" init --handle ops --password "smoke-pass-999" --team core >/dev/null
./target/debug/tapekeepd --db "$TMP_DIR/archive.db" check > "$TMP_DIR/check.txt"
grep -q "sqlite" "$TMP_DIR/check.txt"

ING_TOKEN="$(./target/debug/tapekeepd --db "$TMP_DIR/archive.db" token mint --handle ops --scope ingest --team core | awk '/^token   :/ {print $3}')"
RD_TOKEN="$(./target/debug/tapekeepd --db "$TMP_DIR/archive.db" token mint --handle ops --scope read --team core | awk '/^token   :/ {print $3}')"
EXP_TOKEN="$(./target/debug/tapekeepd --db "$TMP_DIR/archive.db" token mint --handle ops --scope export --team core | awk '/^token   :/ {print $3}')"

PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
./target/debug/tapekeepd --db "$TMP_DIR/archive.db" serve --listen "127.0.0.1:${PORT}" >"$TMP_DIR/daemon.log" 2>&1 &
DAEMON_PID=$!

python3 - "$PORT" <<'PY'
import json, sys, time, urllib.request
url = f"http://127.0.0.1:{sys.argv[1]}/healthz"
for _ in range(50):
    try:
        with urllib.request.urlopen(url, timeout=1) as r:
            if r.status == 200 and json.loads(r.read())["ok"] is True:
                sys.exit(0)
    except Exception:
        time.sleep(0.1)
sys.exit("tapekeepd failed to become healthy")
PY

TK_ENV=(env HOME="$FAKE_HOME" XDG_CONFIG_HOME="$FAKE_HOME/.config" XDG_STATE_HOME="$TMP_DIR/client-state")
"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  --url "http://127.0.0.1:${PORT}" --token "$ING_TOKEN" \
  init --all-repos --workspace "$TMP_DIR/workspace" --namespace core >/dev/null

"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  watch --once >/dev/null

"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  status --json > "$TMP_DIR/status.json"
python3 - "$TMP_DIR/status.json" <<'PY'
import json, sys
st = json.load(open(sys.argv[1]))
assert st["server_reachable"] is True, st
assert st["queue"]["waiting_uploads"] == 0, st
assert st["queue"]["refused_events"] == 0, st
assert st["queue"]["logs_read"] >= 4, st
PY

"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  --url "http://127.0.0.1:${PORT}" --token "$RD_TOKEN" \
  search --limit 20 --json > "$TMP_DIR/search.json"
python3 - "$TMP_DIR/search.json" <<'PY'
import json, sys
found = {s["harness"] for s in json.load(open(sys.argv[1]))}
missing = {"claude-code", "cline", "pi", "aider"} - found
assert not missing, f"search found no session of {sorted(missing)}, only of {sorted(found)}"
PY

"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  --url "http://127.0.0.1:${PORT}" --token "$EXP_TOKEN" \
  export --format parquet --out "$TMP_DIR/export.parquet" >/dev/null

"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  --url "http://127.0.0.1:${PORT}" --token "$EXP_TOKEN" \
  export --format jsonl --out "$TMP_DIR/export.jsonl" >/dev/null

"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  --url "http://127.0.0.1:${PORT}" --token "$EXP_TOKEN" \
  export --format raw-bundle --out "$TMP_DIR/export.tar.zst" >/dev/null

python3 - "$TMP_DIR/export.parquet" "$TMP_DIR/export.jsonl" "$TMP_DIR/archive.db" "$FAKE_KEY" <<'PY'
import pathlib, sys
pq = pathlib.Path(sys.argv[1]).read_bytes()
assert pq[:4] == b"PAR1" and pq[-4:] == b"PAR1", "invalid Parquet PAR1 framing"
jl = pathlib.Path(sys.argv[2]).read_text()
secret = sys.argv[4]
assert secret not in jl, "raw secret leaked to JSONL export"
assert "REDACTED:anthropic_key" in jl, "expected redacted placeholder in JSONL export"
db_bytes = pathlib.Path(sys.argv[3]).read_bytes()
assert secret.encode() not in db_bytes, "raw secret leaked to archive SQLite DB"
PY

echo "[tapekeep-gate] testing live loopback OTLP receiver (tapekeep watch --otlp-listen)..."
OTLP_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  watch --interval-secs 1 --otlp-listen "127.0.0.1:${OTLP_PORT}" >"$TMP_DIR/watch-otlp.log" 2>&1 &
WATCH_OTLP_PID=$!

python3 - "$OTLP_PORT" "$FAKE_KEY" <<'PY'
import json, sys, time, urllib.request
port, secret = sys.argv[1], sys.argv[2]
health = f"http://127.0.0.1:{port}/healthz"
for _ in range(50):
    try:
        with urllib.request.urlopen(health, timeout=1) as r:
            if r.status == 200:
                break
    except Exception:
        time.sleep(0.1)
else:
    sys.exit("OTLP receiver failed to start")
payload = json.dumps({
    "resourceLogs": [{
        "scopeLogs": [{
            "logRecords": [{
                "timeUnixNano": "1766000000000000000",
                "body": {"stringValue": f"Live OTLP smoke ANTHROPIC_API_KEY={secret}"},
                "attributes": [{"key": "session.id", "value": {"stringValue": "otlp-e2e-live"}}]
            }]
        }]
    }]
}).encode()
req = urllib.request.Request(
    f"http://127.0.0.1:{port}/v1/logs",
    data=payload,
    headers={"Content-Type": "application/json"},
    method="POST",
)
with urllib.request.urlopen(req, timeout=3) as r:
    res = json.loads(r.read())
    assert r.status == 200 and res == {"partialSuccess": {}}, res
PY

python3 - "$PORT" "$RD_TOKEN" <<'PY'
import json, sys, time, urllib.request
port, tok = sys.argv[1], sys.argv[2]
for _ in range(40):
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/sessions?harness=otlp&limit=10",
        headers={"Authorization": f"Bearer {tok}"},
    )
    with urllib.request.urlopen(req, timeout=2) as r:
        data = json.loads(r.read())
        sessions = data if isinstance(data, list) else data.get("sessions", [])
        if any(s.get("harness") == "otlp" for s in sessions):
            sys.exit(0)
    time.sleep(0.15)
sys.exit("OTLP session never drained to tapekeepd")
PY

kill -TERM "$WATCH_OTLP_PID" 2>/dev/null || true
wait "$WATCH_OTLP_PID" 2>/dev/null || true
WATCH_OTLP_PID=""

echo "[tapekeep-gate] testing 1-command solo local archive (tapekeep up --once)..."
UP_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
HOME="$FAKE_HOME" XDG_CONFIG_HOME="$FAKE_HOME/.config" XDG_STATE_HOME="$TMP_DIR/up-state" \
  ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/up-cfg" --state-dir "$TMP_DIR/up-state" \
  up --port "$UP_PORT" --tapekeepd ./target/debug/tapekeepd --workspace "$TMP_DIR/workspace" --once > "$TMP_DIR/up.txt"
UP_DAEMON_PID="$(head -n 1 "$TMP_DIR/up-state/local-archive.db.server")"
grep -q "Tapekeep local archive is live" "$TMP_DIR/up.txt"
grep -q "http://127.0.0.1:${UP_PORT}/sessions" "$TMP_DIR/up.txt"
python3 - "$UP_PORT" "$TMP_DIR/up-state/local-archive.db" "$FAKE_KEY" <<'PY'
import json, pathlib, sqlite3, sys, urllib.request
port, db_path, secret = sys.argv[1], sys.argv[2], sys.argv[3]
with urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=2) as r:
    assert r.status == 200 and json.loads(r.read())["ok"] is True
con = sqlite3.connect(db_path)
rows = [r[0] for r in con.execute("SELECT text_body FROM events").fetchall()]
con.close()
joined = "\n".join(rows)
assert secret not in joined, "raw secret leaked to local-archive.db events"
assert "REDACTED:anthropic_key" in joined, f"expected redacted placeholder in local-archive.db events, got {len(rows)} rows"
for suffix in ("", "-wal"):
    p = pathlib.Path(db_path + suffix)
    if p.exists():
        assert secret.encode() not in p.read_bytes(), f"raw secret leaked to {p.name}"
PY
kill -TERM "$UP_DAEMON_PID" 2>/dev/null || true
wait "$UP_DAEMON_PID" 2>/dev/null || true
UP_DAEMON_PID=""

echo "[tapekeep-gate] checking v6 onboarding commands (doctor, completions, mcp config, default-off feedback, failures, stats, backup/restore)..."
"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  --url "http://127.0.0.1:${PORT}" --token "$RD_TOKEN" \
  --json doctor > "$TMP_DIR/doctor.json"
python3 - "$TMP_DIR/doctor.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["redactor_ok"] is True and d["feedback_enabled"] is False, d
assert d["server_ready"] is True and d["server_protocol"] == "1", d
PY

for sh in bash zsh fish; do
  "${TK_ENV[@]}" ./target/debug/tapekeep completions "$sh" > "$TMP_DIR/completions-$sh.txt"
done
grep -q "_tapekeep_completions" "$TMP_DIR/completions-bash.txt"
grep -q "#compdef tapekeep" "$TMP_DIR/completions-zsh.txt"
grep -q "complete -c tapekeep" "$TMP_DIR/completions-fish.txt"

"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  --url "http://127.0.0.1:${PORT}" \
  --json mcp config --client claude-code > "$TMP_DIR/mcp-cfg.json"
python3 - "$TMP_DIR/mcp-cfg.json" <<'PY'
import json, sys
c = json.load(open(sys.argv[1]))
assert "mcpServers" in c["config"] and "tapekeep" in c["config"]["mcpServers"], c
PY

set +e
"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  --json feedback send --summary "default off probe" >"$TMP_DIR/fb-off.out" 2>"$TMP_DIR/fb-off.err"
FB_RC=$?
set -e
if [[ "$FB_RC" -ne 3 ]]; then
  echo "FAIL: expected exit code 3 for default-off feedback send, got $FB_RC" >&2
  cat "$TMP_DIR/fb-off.err" >&2
  exit 1
fi
grep -q "E_FEEDBACK_DISABLED" "$TMP_DIR/fb-off.err"

"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  --url "http://127.0.0.1:${PORT}" --token "$RD_TOKEN" \
  --json failures --limit 5 > "$TMP_DIR/failures.json"
"${TK_ENV[@]}" ./target/debug/tapekeep \
  --config-dir "$TMP_DIR/client-cfg" --state-dir "$TMP_DIR/client-state" \
  --url "http://127.0.0.1:${PORT}" --token "$RD_TOKEN" \
  --json stats > "$TMP_DIR/stats.json"
python3 - "$TMP_DIR/stats.json" <<'PY'
import json, sys
s = json.load(open(sys.argv[1]))
assert s["session_count"] >= 4, s
PY

./target/debug/tapekeepd --db "$TMP_DIR/archive.db" doctor --bundle --out "$TMP_DIR/doctor-bundle.json" >/dev/null
python3 - "$TMP_DIR/doctor-bundle.json" <<'PY'
import json, sys
b = json.load(open(sys.argv[1]))
assert b["service"] == "tapekeepd" and b["diagnostics"]["integrity_ok"] is True, b
PY
./target/debug/tapekeepd --db "$TMP_DIR/archive.db" backup "$TMP_DIR/archive-copy.db" >/dev/null
./target/debug/tapekeepd --db "$TMP_DIR/restored.db" restore "$TMP_DIR/archive-copy.db" >/dev/null
./target/debug/tapekeepd --db "$TMP_DIR/restored.db" check > "$TMP_DIR/check-restored.txt"
grep -q "sqlite" "$TMP_DIR/check-restored.txt"

echo "[tapekeep-gate] checking install.sh slow-link timing and verification (install-tui.py)..."
python3 -IB tests/install-tui.py

echo "[tapekeep-gate] checking interactive setup TUI live in a PTY (setup-tui.py)..."
python3 -IB tests/setup-tui.py --bins ./target/debug

echo "[tapekeep-gate] verifying archive daemon has zero lead-capture routes..."
if grep -rn "interest_leads\|/interest/releases\|/interest/enterprise" crates/tapekeep-server/src/; then
  echo "FAIL: tapekeepd must never contain public lead-capture routes or tables" >&2
  exit 1
fi

echo "[tapekeep-gate] PASS"
