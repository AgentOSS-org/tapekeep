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

echo "[ttfv-soak-gate] building release tapekeep and tapekeepd..."
cargo build --release ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} -p tapekeep-cli --bin tapekeep -p tapekeep-server --bin tapekeepd

CLI_BIN="$REPO_ROOT/target/release/tapekeep"
DAEMON_BIN="$REPO_ROOT/target/release/tapekeepd"

RELEASE_SETTINGS="$(sed -n '/^\[profile\.release\]$/,/^$/p' Cargo.toml | sed '1d;/^$/d' | tr -d ' "' | paste -sd ' ')"
echo "[ttfv-soak-gate] building the tapekeep people download, with the settings in Cargo.toml: ${RELEASE_SETTINGS}"
# why: CI switches link-time optimization off for test builds, which makes a program 2 MB bigger than the one we ship
(
  while read -r name; do unset "$name"; done < <(compgen -e CARGO_PROFILE_RELEASE_)
  cargo build --release ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} -p tapekeep-cli --bin tapekeep --target-dir "$REPO_ROOT/target/as-shipped"
)
CLI_BYTES="$(wc -c < "$REPO_ROOT/target/as-shipped/release/tapekeep" | tr -d ' ')"
MAX_CLI_BYTES=$((12 * 1024 * 1024))
if (( CLI_BYTES > MAX_CLI_BYTES )); then
  echo "FAIL: the tapekeep people download is ${CLI_BYTES} bytes (budget <= ${MAX_CLI_BYTES}; ${RELEASE_SETTINGS})" >&2
  exit 1
fi
echo "[ttfv-soak-gate] size of the tapekeep people download OK: ${CLI_BYTES} bytes (<= ${MAX_CLI_BYTES}; ${RELEASE_SETTINGS})"

python3 - "$CLI_BIN" <<'PY'
import statistics, subprocess, sys, time
cli = sys.argv[1]
times = []
for _ in range(15):
    t0 = time.perf_counter()
    subprocess.run([cli, "--help"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    times.append((time.perf_counter() - t0) * 1000.0)
med = statistics.median(times)
print(f"[ttfv-soak-gate] CLI --help median latency: {med:.2f} ms (budget <= 25.00 ms)")
assert med <= 25.0, f"CLI --help median {med:.2f} ms exceeds 25 ms budget"
PY

# why: in memory, so that this times our program and not what other jobs do to the disk; a store test counts the disk waits
FAST_TMP="${TMPDIR:-/tmp}"
if [[ -w /dev/shm ]] && (( $(df -Pk /dev/shm | awk 'NR == 2 { print $4 }') > 262144 )); then
  FAST_TMP=/dev/shm
fi
TMP_DIR="$(mktemp -d "$FAST_TMP/tapekeep-first-start.XXXXXX")"
SOAK_PID=""
ttfv_gate_cleanup() {
  if [[ -n "$SOAK_PID" ]]; then
    kill -TERM "$SOAK_PID" 2>/dev/null || true
    wait "$SOAK_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP_DIR"
}
trap ttfv_gate_cleanup EXIT
GATE_FILES="$TMP_DIR"

FAKE_HOME="$TMP_DIR/home"
FAKE_KEY="sk-ant-api03-""soakgateplaceholderkey1234567890"
mkdir -p "$FAKE_HOME/.claude/projects/soak-repo" "$FAKE_HOME/.codex/sessions/2026/12/18"
cat > "$FAKE_HOME/.claude/projects/soak-repo/s1.jsonl" <<EOF
{"type":"user","uuid":"u1","timestamp":"2026-12-18T12:00:00Z","message":{"role":"user","content":"Debug WAL lock ANTHROPIC_API_KEY=${FAKE_KEY}"}}
{"type":"assistant","uuid":"a1","timestamp":"2026-12-18T12:00:05Z","message":{"id":"msg_1","role":"assistant","model":"claude-sonnet-4","usage":{"input_tokens":1200,"output_tokens":180,"cache_read_input_tokens":900},"content":[{"type":"text","text":"Fixed checkpoint ordering cleanly."}]}}
EOF
cat > "$FAKE_HOME/.codex/sessions/2026/12/18/rollout-1.jsonl" <<'EOF'
{"type":"session_meta","timestamp":"2026-12-18T12:05:00Z","payload":{"id":"codex-soak-1","cwd":"/tmp/demo"}}
{"type":"event_msg","timestamp":"2026-12-18T12:05:02Z","payload":{"type":"user_message","message":"Check retry jitter"}}
EOF

PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"

TTFV_SECS="$(python3 - "$CLI_BIN" "$DAEMON_BIN" "$FAKE_HOME" "$TMP_DIR" "$PORT" <<'PY'
import json, os, subprocess, sys, time, urllib.request
cli, daemon, fake_home, tmp, port = sys.argv[1:6]
env = os.environ.copy()
env["HOME"] = fake_home
env["XDG_CONFIG_HOME"] = f"{fake_home}/.config"
env["XDG_STATE_HOME"] = f"{tmp}/state"

t0 = time.perf_counter()
subprocess.run([cli, "audit", "--share"], env=env, stdout=subprocess.DEVNULL, check=True)
subprocess.run(
    [
        cli,
        "--config-dir", f"{tmp}/cfg",
        "--state-dir", f"{tmp}/state",
        "up",
        "--handle", "local",
        "--port", port,
        "--tapekeepd", daemon,
        "--once",
    ],
    env=env,
    stdout=subprocess.DEVNULL,
    check=True,
)
with urllib.request.urlopen(f"http://127.0.0.1:{port}/readyz", timeout=3) as r:
    assert r.status == 200 and json.loads(r.read())["ready"] is True
elapsed = time.perf_counter() - t0
print(f"{elapsed:.3f}")
PY
)"

SOAK_PID="$(head -n 1 "$TMP_DIR/state/local-archive.db.server")"
echo "[ttfv-soak-gate] offline fresh-quickstart TTFV: ${TTFV_SECS}s (budget <= 15.0s), files in ${FAST_TMP}"
python3 - "$TTFV_SECS" <<'PY'
import sys
val = float(sys.argv[1])
assert val <= 15.0, f"TTFV {val:.3f}s exceeds 15.0s budget"
PY

RD_TOK="$("$DAEMON_BIN" --db "$TMP_DIR/state/local-archive.db" token mint --handle local --scope read --team local | awk '/^token   :/ {print $3}')"
MCP_TOK="$("$DAEMON_BIN" --db "$TMP_DIR/state/local-archive.db" token mint --handle local --scope mcp_read --team local | awk '/^token   :/ {print $3}')"

echo "[ttfv-soak-gate] running 160-request concurrent HTTP + MCP soak against pid ${SOAK_PID}..."
python3 - "$PORT" "$RD_TOK" "$MCP_TOK" "$SOAK_PID" <<'PY'
import concurrent.futures, json, os, sys, urllib.request

port, rd_tok, mcp_tok, pid = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
base = f"http://127.0.0.1:{port}"

def proc_stats(p: int) -> tuple[int, int]:
    fds = len(os.listdir(f"/proc/{p}/fd"))
    rss_kb = 0
    for ln in open(f"/proc/{p}/status"):
        if ln.startswith("VmRSS:"):
            rss_kb = int(ln.split()[1])
            break
    return fds, rss_kb

fd0, rss0 = proc_stats(pid)

def hit(i: int) -> None:
    if i % 4 == 0:
        req = urllib.request.Request(
            f"{base}/v1/sessions?limit=20",
            headers={"Authorization": f"Bearer {rd_tok}", "X-Tapekeep-Protocol": "1"},
        )
        with urllib.request.urlopen(req, timeout=4) as r:
            assert r.status == 200
    elif i % 4 == 1:
        req = urllib.request.Request(
            f"{base}/v1/stats",
            headers={"Authorization": f"Bearer {rd_tok}", "X-Tapekeep-Protocol": "1"},
        )
        with urllib.request.urlopen(req, timeout=4) as r:
            assert r.status == 200
            assert json.loads(r.read())["session_count"] >= 2
    elif i % 4 == 2:
        with urllib.request.urlopen(f"{base}/metrics", timeout=4) as r:
            assert r.status == 200 and b"tapekeep_sessions_total" in r.read()
    else:
        body = json.dumps({"jsonrpc": "2.0", "id": i, "method": "tools/list", "params": {}}).encode()
        req = urllib.request.Request(
            f"{base}/mcp",
            data=body,
            method="POST",
            headers={
                "Authorization": f"Bearer {mcp_tok}",
                "Content-Type": "application/json",
                "X-Tapekeep-Protocol": "1",
            },
        )
        with urllib.request.urlopen(req, timeout=4) as r:
            assert r.status == 200 and b"search_traces" in r.read()

with concurrent.futures.ThreadPoolExecutor(max_workers=8) as ex:
    futs = [ex.submit(hit, i) for i in range(160)]
    for f in futs:
        f.result()

fd1, rss1 = proc_stats(pid)
fd_delta = fd1 - fd0
rss_delta_mb = (rss1 - rss0) / 1024.0
print(f"[ttfv-soak-gate] soak OK: 160/160 succeeded (fd {fd0}->{fd1}, rss {rss0/1024:.1f}->{rss1/1024:.1f} MiB)")
assert fd_delta <= 32, f"FD leak detected: delta {fd_delta}"
assert rss_delta_mb <= 64.0, f"RSS growth {rss_delta_mb:.1f} MiB exceeds 64 MiB"
PY

echo "[ttfv-soak-gate] checking graceful SIGTERM drain (<2s)..."
python3 - "$SOAK_PID" <<'PY'
import os, signal, sys, time
pid = int(sys.argv[1])
t0 = time.perf_counter()
os.kill(pid, signal.SIGTERM)
while time.perf_counter() - t0 < 2.0:
    try:
        os.kill(pid, 0)
        st = open(f"/proc/{pid}/status").read()
        if "\nState:\tZ" in st or st.startswith("State:\tZ"):
            print(f"[ttfv-soak-gate] graceful SIGTERM exited in {(time.perf_counter()-t0)*1000:.1f} ms")
            sys.exit(0)
        time.sleep(0.05)
    except (ProcessLookupError, FileNotFoundError):
        print(f"[ttfv-soak-gate] graceful SIGTERM exited in {(time.perf_counter()-t0)*1000:.1f} ms")
        sys.exit(0)
sys.exit("tapekeepd did not exit within 2s on SIGTERM")
PY
SOAK_PID=""

sh -n "$REPO_ROOT/install/install.sh"
"$REPO_ROOT/install/install.sh" --help >/dev/null
bash "$REPO_ROOT/tests/installer-lifecycle.sh"

# why: otherwise this test runs only on the Macs and Windows machines of a release, and a fault in it stops the release
tar -czf "$TMP_DIR/release.tar.gz" -C "$REPO_ROOT/target/release" tapekeep tapekeepd
WAY=(python3 "$REPO_ROOT/tests/installer-real.py" --offline "$TMP_DIR/release.tar.gz")
# why: the test needs the usual port, and in a network of its own nobody else has it
if unshare --user --map-current-user --keep-caps --net true 2>/dev/null; then
  unshare --user --map-current-user --keep-caps --net sh -c 'ip link set lo up && exec "$@"' sh "${WAY[@]}"
elif ! (exec 3<> /dev/tcp/127.0.0.1/7620) 2>/dev/null; then
  "${WAY[@]}"
else
  echo "[ttfv-soak-gate] NOT CHECKED: tests/installer-real.py (port 7620 is taken here)"
fi
echo "[ttfv-soak-gate] PASS"
