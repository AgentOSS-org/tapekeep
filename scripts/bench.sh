#!/usr/bin/env bash
# why: repeats the numbers on the website: program size, --help latency, and events read, redacted and queued per second
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

CARGO_FLAGS=()
if cargo metadata --offline --locked >/dev/null 2>&1; then
  CARGO_FLAGS+=(--offline)
fi

cargo build --release ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} -p tapekeep-cli --bin tapekeep -p tapekeep-server --bin tapekeepd

BIN_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/release"
CLI_BIN="$BIN_DIR/tapekeep"
DAEMON_BIN="$BIN_DIR/tapekeepd"

CLI_BYTES="$(wc -c < "$CLI_BIN" | tr -d ' ')"
DAEMON_BYTES="$(wc -c < "$DAEMON_BIN" | tr -d ' ')"

python3 - "$CLI_BIN" "$CLI_BYTES" "$DAEMON_BYTES" <<'PY'
import json, os, random, sqlite3, statistics, subprocess, sys, tempfile, time, uuid

cli, cli_bytes, daemon_bytes = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])

SESSIONS, LINES, RUNS = 100, 500, 3
WORDS = """parse read write fetch build token cache index queue batch retry merge split route query store session event
trace audit export import config schema server client worker thread buffer stream socket header""".split()
FAKE_KEY = "ANTHROPIC_API_KEY=sk-ant-api03-" + "b" * 32
rnd = random.Random(1)


def text(low, high):
    return " ".join(rnd.choices(WORDS, k=rnd.randint(low, high) // 7))


def content(n, call):
    if n % 4 == 0:
        return "user", text(40, 400) + (" " + FAKE_KEY if n % 20 == 0 else "")
    if n % 4 == 1:
        return "assistant", [{"type": "tool_use", "id": call, "name": "Bash", "input": {"command": "cargo test " + text(30, 60)}}]
    if n % 4 == 2:
        return "user", [{"type": "tool_result", "tool_use_id": call, "content": text(200, 6000)}]
    return "assistant", [{"type": "text", "text": text(80, 700)}]


def write_sessions(home):
    folder = os.path.join(home, ".claude", "projects", "bench")
    os.makedirs(folder)
    size = 0
    for s in range(SESSIONS):
        sid = str(uuid.UUID(int=rnd.getrandbits(128), version=4))
        with open(os.path.join(folder, sid + ".jsonl"), "w", encoding="utf-8") as f:
            for n in range(LINES):
                role, body = content(n, f"toolu_{s}_{n - n % 4}")
                message = {"role": role, "content": body}
                if role == "assistant":
                    message |= {"model": "claude-sonnet-5-6", "id": f"msg_{s}_{n}", "usage": {"input_tokens": 5, "output_tokens": 90}}
                size += f.write(json.dumps({
                    "type": role, "uuid": str(uuid.UUID(int=rnd.getrandbits(128))), "sessionId": sid, "message": message,
                    "timestamp": f"2026-12-18T{n // 3600:02}:{n // 60 % 60:02}:{n % 60:02}.000Z",
                }) + "\n")
    return size


with tempfile.TemporaryDirectory() as home:
    # why: a CLAUDE_CONFIG_DIR or CODEX_HOME from your shell would make it read your real sessions
    env = {"HOME": home, "PATH": "/usr/bin:/bin"}

    help_ms = []
    for _ in range(100):
        t0 = time.perf_counter()
        subprocess.run([cli, "--help"], env=env, stdout=subprocess.DEVNULL, check=True)
        help_ms.append((time.perf_counter() - t0) * 1000.0)

    log_bytes = write_sessions(home)
    seconds = []
    for run in range(RUNS):
        state = os.path.join(home, f"state-{run}")
        cmd = [cli, "watch", "--once", "--all-repos", "--state-dir", state, "--config-dir", os.path.join(home, "conf"),
               "--url", "http://127.0.0.1:1", "--token", "tk_ing_bench", "--max-spool-mb", "4096"]
        t0 = time.perf_counter()
        done = subprocess.run(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        seconds.append(time.perf_counter() - t0)
        db = sqlite3.connect(os.path.join(state, "client.db"))
        queued = db.execute("SELECT SUM(events) FROM uploads").fetchone()[0]
        db.close()
        if queued != SESSIONS * LINES:
            sys.exit(f"queued {queued} of {SESSIONS * LINES} events, so this is no measurement:\n{done.stdout[-2000:]}")

help_ms.sort()
rates = [round(SESSIONS * LINES / s) for s in seconds]
print(json.dumps({
    "tapekeep_cli_bytes": cli_bytes,
    "tapekeepd_bytes": daemon_bytes,
    "cli_help_p50_ms": round(statistics.median(help_ms), 2),
    "cli_help_p95_ms": round(help_ms[94], 2),
    "events": SESSIONS * LINES,
    "bytes_per_event": round(log_bytes / (SESSIONS * LINES)),
    "read_redact_queue_events_per_sec": round(statistics.median(rates)),
    "each_run": rates,
    "load_average_at_the_end": round(os.getloadavg()[0], 1),
}, indent=2))
PY
