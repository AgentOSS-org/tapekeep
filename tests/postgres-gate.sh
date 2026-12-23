#!/usr/bin/env bash

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
# shellcheck source=tests/say-why.sh
source tests/say-why.sh
unset CLAUDE_CONFIG_DIR CODEX_HOME XDG_DATA_HOME

if ! command -v cargo >/dev/null 2>&1; then
  if [[ "${REQUIRE_GATE_DEPS:-0}" == "1" ]]; then
    echo "FATAL: missing gate dependency: cargo (REQUIRE_GATE_DEPS=1)" >&2
    exit 2
  fi
  echo "SKIP: cargo not installed"
  exit 0
fi

# why: some callers give the tests an empty HOME, and the programs are in the account's real one
ACCOUNT_HOME="$(python3 -c 'import os, pwd; print(pwd.getpwuid(os.getuid()).pw_dir)')"
CANDIDATES=()
[[ -z "${TAPEKEEP_PG_BIN:-}" ]] || CANDIDATES+=("$TAPEKEEP_PG_BIN")
ON_PATH="$(command -v postgres || true)"
[[ -z "$ON_PATH" ]] || CANDIDATES+=("$(dirname "$ON_PATH")")
CANDIDATES+=("$ACCOUNT_HOME/.local/pgsql/bin")
for dir in /usr/lib/postgresql/*/bin /usr/pgsql-*/bin /opt/homebrew/opt/postgresql@*/bin; do
  CANDIDATES+=("$dir")
done

PG_BIN=""
for dir in "${CANDIDATES[@]}"; do
  [[ -x "$dir/postgres" && -x "$dir/initdb" ]] || continue
  VERSION="$("$dir/postgres" --version 2>/dev/null | sed -n 's/^[^0-9]*\([0-9][0-9]*\).*/\1/p')"
  if [[ "${VERSION:-0}" -ge 16 ]]; then
    PG_BIN="$dir"
    break
  fi
done
if [[ -z "$PG_BIN" ]]; then
  echo "FAIL: no PostgreSQL 16 or newer found, so nothing was tested on PostgreSQL." >&2
  echo "      Install it, or set TAPEKEEP_PG_BIN to the folder with postgres and initdb. Looked in:" >&2
  printf '        %s\n' "${CANDIDATES[@]}" >&2
  exit 1
fi
echo "[postgres-gate] $("$PG_BIN/postgres" --version) from $PG_BIN"

# why: a socket path may hold about 100 characters, and TMPDIR can already be long
ROOT="${TMPDIR:-/tmp}"
[[ "${#ROOT}" -le 60 ]] || ROOT=/tmp
WORK="$(mktemp -d "$ROOT/tapekeep-pg.XXXXXX")"
GATE_FILES="$WORK"
PG_PID=""
stop_postgres() {
  trap '' INT TERM
  if [[ -n "$PG_PID" ]]; then
    kill -INT "$PG_PID" 2>/dev/null || true
    wait "$PG_PID" 2>/dev/null || true
  fi
  rm -rf "$WORK"
}
trap stop_postgres EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

"$PG_BIN/initdb" -D "$WORK/data" -U tapekeep --auth=trust -E UTF8 --locale=C --no-sync >"$WORK/initdb.log" 2>&1 \
  || { echo "FAIL: initdb failed" >&2; cat "$WORK/initdb.log" >&2; exit 1; }

# why: if this script is killed outright, the server must still stop
DIES_WITH_US=()
if setpriv --pdeathsig INT true 2>/dev/null; then
  DIES_WITH_US=(setpriv --pdeathsig INT)
fi
${DIES_WITH_US[@]+"${DIES_WITH_US[@]}"} "$PG_BIN/postgres" -D "$WORK/data" -k "$WORK" \
  -c listen_addresses= -c max_connections=400 -c fsync=off -c synchronous_commit=off -c full_page_writes=off \
  >"$WORK/server.log" 2>&1 &
PG_PID=$!
for _ in $(seq 150); do
  grep -q "ready to accept connections" "$WORK/server.log" && break
  kill -0 "$PG_PID" 2>/dev/null || break
  sleep 0.1
done
if ! grep -q "ready to accept connections" "$WORK/server.log"; then
  echo "FAIL: PostgreSQL did not start" >&2
  cat "$WORK/server.log" >&2
  exit 1
fi

export TAPEKEEP_TEST_POSTGRES_URL="postgres://tapekeep@${WORK//\//%2F}/postgres"
CARGO_FLAGS=()
if cargo metadata --offline --locked >/dev/null 2>&1; then
  CARGO_FLAGS+=(--offline)
fi
RC=0
cargo test ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} --no-fail-fast -p tapekeep-store -p tapekeep-server -p tapekeep-mcp \
  -- --show-output >"$WORK/tests.log" 2>&1 || RC=$?

if [[ "$RC" -ne 0 ]]; then
  cat "$WORK/tests.log"
  echo "--- errors in the PostgreSQL log"
  grep -A6 "ERROR:\|FATAL:\|PANIC:" "$WORK/server.log" | tail -60 || true
  echo "FAIL: tests failed on PostgreSQL" >&2
  exit 1
fi
if grep -B3 "NOT CHECKED on PostgreSQL" "$WORK/tests.log"; then
  echo "FAIL: the tests above were skipped on PostgreSQL" >&2
  exit 1
fi
grep "^test result" "$WORK/tests.log" | grep -v " 0 passed"
# why: template1, template0 and postgres are always there, so a fourth one was made by the tests
DATABASES="$(find "$WORK/data/base" -mindepth 1 -maxdepth 1 -type d -name '[0-9]*' | wc -l)"
if [[ "$DATABASES" -le 3 ]]; then
  echo "FAIL: the tests passed but made no database, so they did not use this PostgreSQL" >&2
  exit 1
fi
echo "[postgres-gate] PASS ($((DATABASES - 3)) databases made by the tests)"
