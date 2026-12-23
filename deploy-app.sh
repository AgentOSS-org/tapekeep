#!/usr/bin/env bash

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deploy/serve-lib.sh
source "${REPO_ROOT}/deploy/serve-lib.sh"

print_banner() {
  cat <<'EOF'
Purpose:   Build, stage, health-check, and run tapekeepd (shared AI trace archive + VPC console).
Est. cost: $0/mo on local SQLite WAL; ~$10-40/mo on a single VPC VM + optional PostgreSQL instance.
EOF
}

LISTEN_HOST="${TAPEKEEP_HOST:-127.0.0.1}"
PORT="${TAPEKEEP_PORT:-7620}"
STATE_DIR="${TAPEKEEP_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/tapekeep/app}"
DB_PATH=""
POSTGRES_URL="${DATABASE_URL:-}"
SECURE_COOKIES=0
DRY_RUN=0
STOP_ONLY=0
FOREGROUND=0
NO_BUILD=0
OVERRIDE_BIN=""

usage() {
  print_banner
  cat <<'EOF'
Usage: ./deploy-app.sh [options]
  --port <1-65535>        Listen port (default: 7620)
  --listen <host>         Bind host (default: 127.0.0.1)
  --db <path>             SQLite WAL database path (default: <state-dir>/tapekeepd.db)
  --postgres-url <url>    Use PostgreSQL instead of SQLite WAL
  --secure-cookies        Mark session cookies Secure (enable behind TLS)
  --state-dir <dir>       Release staging & PID directory
  --binary <path>         Stage an explicit tapekeepd executable instead of building
  --no-build              Reuse existing target/release/tapekeepd without compiling
  --foreground            Run staged release in foreground (for systemd/launchd)
  --dry-run               Validate flags, run non-SO_REUSEADDR port preflight, print plan
  --stop                  Stop tracked tapekeepd instance cleanly
  -h, --help              Show this help
EOF
}

while (( $# > 0 )); do
  case "$1" in
    --port)
      (( $# >= 2 )) || tk_die "--port requires a value"
      PORT="$2"; shift 2 ;;
    --listen)
      (( $# >= 2 )) || tk_die "--listen requires a value"
      LISTEN_HOST="$2"; shift 2 ;;
    --db)
      (( $# >= 2 )) || tk_die "--db requires a value"
      DB_PATH="$2"; shift 2 ;;
    --postgres-url)
      (( $# >= 2 )) || tk_die "--postgres-url requires a value"
      POSTGRES_URL="$2"; shift 2 ;;
    --secure-cookies)
      SECURE_COOKIES=1; shift ;;
    --state-dir)
      (( $# >= 2 )) || tk_die "--state-dir requires a value"
      STATE_DIR="$2"; shift 2 ;;
    --binary)
      (( $# >= 2 )) || tk_die "--binary requires a value"
      OVERRIDE_BIN="$2"; shift 2 ;;
    --no-build)
      NO_BUILD=1; shift ;;
    --foreground)
      FOREGROUND=1; shift ;;
    --dry-run)
      DRY_RUN=1; shift ;;
    --stop)
      STOP_ONLY=1; shift ;;
    -h|--help)
      usage; exit 0 ;;
    *)
      tk_die "unknown argument: $1 (try --help)" ;;
  esac
done

if (( STOP_ONLY == 1 )); then
  tk_stop_service "$STATE_DIR" "tapekeepd"
  exit 0
fi

if [[ -z "$DB_PATH" ]]; then
  DB_PATH="${STATE_DIR}/tapekeepd.db"
fi

RUN_ARGS=(--db "$DB_PATH")
if [[ -n "$POSTGRES_URL" ]]; then
  RUN_ARGS+=(--postgres-url "$POSTGRES_URL")
fi
RUN_ARGS+=(serve --listen "${LISTEN_HOST}:${PORT}")
if (( SECURE_COOKIES == 1 )); then
  RUN_ARGS+=(--secure-cookies)
fi

print_banner
tk_deploy_service \
  "$REPO_ROOT" \
  "tapekeepd" \
  "tapekeep-server" \
  "$STATE_DIR" \
  "$LISTEN_HOST" \
  "$PORT" \
  "$DRY_RUN" \
  "$FOREGROUND" \
  "$NO_BUILD" \
  "$OVERRIDE_BIN" \
  "db=${DB_PATH}|pg=${POSTGRES_URL}|sc=${SECURE_COOKIES}" \
  "${RUN_ARGS[@]}"
