#!/usr/bin/env bash

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"
# shellcheck source=tests/say-why.sh
source tests/say-why.sh

if ! command -v cargo >/dev/null 2>&1; then
  if [[ "${REQUIRE_GATE_DEPS:-0}" == "1" ]]; then
    echo "FATAL: missing gate dependency: cargo (REQUIRE_GATE_DEPS=1)" >&2
    exit 2
  fi
  echo "SKIP: cargo not installed"
  exit 0
fi

bash -n deploy/serve-lib.sh
bash -n deploy-app.sh

CARGO_FLAGS=()
if cargo metadata --offline --locked >/dev/null 2>&1; then
  CARGO_FLAGS+=(--offline)
fi
echo "[deploy-gate] building release binaries (tapekeepd)..."
cargo build --release ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} -p tapekeep-server --bin tapekeepd

TMP_DIR="$(mktemp -d)"
FOREIGN_PID=""
IMAGE_NAME="tapekeep-deploy-gate-$$"
cleanup() {
  if command -v docker >/dev/null 2>&1; then
    timeout 30 docker rm -f "$IMAGE_NAME" >/dev/null 2>&1 || true
    timeout 30 docker volume rm "$IMAGE_NAME" >/dev/null 2>&1 || true
    timeout 30 docker rmi -f "$IMAGE_NAME" >/dev/null 2>&1 || true
  fi
  ./deploy-app.sh --state-dir "$TMP_DIR/app-state" --stop >/dev/null 2>&1 || true
  if [[ -n "$FOREIGN_PID" ]] && kill -0 "$FOREIGN_PID" 2>/dev/null; then
    kill -TERM "$FOREIGN_PID" 2>/dev/null || true
    wait "$FOREIGN_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT
GATE_FILES="$TMP_DIR"

pick_free_port() {
  python3 - <<'PY'
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

echo "[deploy-gate] verifying invalid port rejection..."
for bad_port in 0 65536 abc ""; do
  if ./deploy-app.sh --state-dir "$TMP_DIR/bad" --port "$bad_port" --dry-run >/dev/null 2>&1; then
    echo "FAIL: deploy-app.sh accepted invalid port '${bad_port}'" >&2
    exit 1
  fi
done
if ./deploy-app.sh --state-dir "$TMP_DIR/bad" --port >/dev/null 2>&1; then
  echo "FAIL: deploy-app.sh accepted missing --port value" >&2
  exit 1
fi

OCC_PORT="$(pick_free_port)"
echo "[deploy-gate] verifying occupied-port refusal (exit 2, foreign listener untouched) on port ${OCC_PORT}..."
python3 - "$OCC_PORT" <<'PY' &
import socket, sys, time
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.bind(("127.0.0.1", int(sys.argv[1])))
s.listen(5)
time.sleep(60)
PY
FOREIGN_PID=$!
sleep 0.3
kill -0 "$FOREIGN_PID"

set +e
./deploy-app.sh --state-dir "$TMP_DIR/occ-app" --port "$OCC_PORT" --no-build --dry-run >"$TMP_DIR/occupied.txt" 2>&1
rc=$?
set -e
if [[ "$rc" -ne 2 ]]; then
  echo "FAIL: expected exit 2 on occupied port, got ${rc}" >&2
  cat "$TMP_DIR/occupied.txt" >&2
  exit 1
fi
if ! kill -0 "$FOREIGN_PID" 2>/dev/null; then
  echo "FAIL: foreign listener was killed during occupied-port refusal!" >&2
  exit 1
fi
kill -TERM "$FOREIGN_PID" 2>/dev/null || true
wait "$FOREIGN_PID" 2>/dev/null || true
FOREIGN_PID=""

APP_PORT="$(pick_free_port)"

echo "[deploy-gate] checking dry-run and live deploy for deploy-app.sh on port ${APP_PORT}..."
./deploy-app.sh --state-dir "$TMP_DIR/app-state" --port "$APP_PORT" --no-build --dry-run > "$TMP_DIR/dry-run.txt"
grep -q "port_preflight=ok" "$TMP_DIR/dry-run.txt"
./deploy-app.sh --state-dir "$TMP_DIR/app-state" --port "$APP_PORT" --no-build

PID1="$(cat "$TMP_DIR/app-state/run.pid")"
EXE1="$(readlink -f "/proc/${PID1}/exe")"
case "$EXE1" in
  "$TMP_DIR/app-state/releases/"*) ;;
  *)
    echo "FAIL: tapekeepd ran from unexpected path '${EXE1}' (must run from staged release dir)" >&2
    exit 1 ;;
esac

./deploy-app.sh --state-dir "$TMP_DIR/app-state" --port "$APP_PORT" --no-build
PID2="$(cat "$TMP_DIR/app-state/run.pid")"
if [[ "$PID1" != "$PID2" ]]; then
  echo "FAIL: idempotent redeploy changed PID (${PID1} -> ${PID2})" >&2
  exit 1
fi

BROKEN_BIN="$TMP_DIR/broken-tapekeepd"
cat > "$BROKEN_BIN" <<'EOF'
#!/usr/bin/env bash
exit 1
EOF
chmod +x "$BROKEN_BIN"

echo "[deploy-gate] verifying automatic rollback on broken release..."
if TAPEKEEP_HEALTH_TIMEOUT=3 ./deploy-app.sh --state-dir "$TMP_DIR/app-state" --port "$APP_PORT" --binary "$BROKEN_BIN" >"$TMP_DIR/broken.txt" 2>&1; then
  echo "FAIL: broken binary deploy unexpectedly succeeded" >&2
  cat "$TMP_DIR/broken.txt" >&2
  exit 1
fi
PID_RB="$(cat "$TMP_DIR/app-state/run.pid")"
kill -0 "$PID_RB"
python3 - "$APP_PORT" "$PID_RB" <<'PY'
import json, sys, urllib.request
port, pid = sys.argv[1], int(sys.argv[2])
data = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=2).read())
assert data["ok"] is True and data["service"] == "tapekeepd" and data["pid"] == pid, data
PY

rm -rf "$TMP_DIR/app-state/releases"
./deploy-app.sh --state-dir "$TMP_DIR/app-state" --stop
# shellcheck source=deploy/serve-lib.sh
source deploy/serve-lib.sh
if tk_pid_alive "$PID_RB"; then
  echo "FAIL: tapekeepd still alive after --stop" >&2
  exit 1
fi

echo "[deploy-gate] starting the container image the way docker-compose.yml does..."
BASE_IMAGE="$(sed -n 's/^FROM \([^ ]*\)$/\1/p' Dockerfile | tail -n 1)"
if ! timeout 20 docker info >/dev/null 2>&1; then
  echo "[deploy-gate] NOT CHECKED: Docker is not available here, so the container was not started"
elif ! timeout 120 docker pull -q "$BASE_IMAGE" >/dev/null 2>&1; then
  echo "[deploy-gate] NOT CHECKED: ${BASE_IMAGE} could not be downloaded, so the container was not started"
else
  # why: the compile step is swapped for the server built above, and every other line of the Dockerfile runs as written
  IMAGE_DIR="$TMP_DIR/image"
  mkdir -p "$IMAGE_DIR/target/release"
  cp target/release/tapekeepd "$IMAGE_DIR/target/release/tapekeepd"
  cp target/release/tapekeepd "$IMAGE_DIR/target/release/tapekeep"
  sed -e 's/^FROM rust:.* AS builder$/FROM busybox:stable AS builder/' -e '/^COPY [^-]/d' \
    -e 's|^RUN cargo build .*|COPY target/release ./target/release|' Dockerfile >"$IMAGE_DIR/Dockerfile"
  if grep -Eq 'cargo|rust:' "$IMAGE_DIR/Dockerfile"; then
    echo "FAIL: the container check no longer recognises the compile step in Dockerfile" >&2
    exit 1
  fi
  image_runs() {
    timeout 180 docker build -q -t "$IMAGE_NAME" "$IMAGE_DIR" >"$TMP_DIR/image-build.txt" 2>&1 || { cat "$TMP_DIR/image-build.txt" >&2; exit 1; }
    timeout 30 docker run --rm "$IMAGE_NAME" --version >"$TMP_DIR/image-version.txt" 2>&1 || ! grep -q GLIBC "$TMP_DIR/image-version.txt"
  }
  runs=1
  if ! image_runs; then
    # why: a server built on a newer Linux needs the same image with a newer C library
    sed -i 's/cc-debian12/cc-debian13/' "$IMAGE_DIR/Dockerfile"
    image_runs || runs=0
  fi
  if [[ "$runs" == 0 ]]; then
    echo "[deploy-gate] NOT CHECKED: this machine's C library is newer than the image's, so its build cannot run there"
  else
    timeout 30 docker run -d --name "$IMAGE_NAME" --read-only --cap-drop ALL --security-opt no-new-privileges:true \
      -v "$IMAGE_NAME:/var/lib/tapekeep" "$IMAGE_NAME" >/dev/null
    for round in first second; do
      ready=0
      for _ in $(seq 40); do
        if timeout 10 docker exec "$IMAGE_NAME" /usr/local/bin/tapekeepd --db /var/lib/tapekeep/archive.db check >"$TMP_DIR/image-check.txt" 2>&1; then
          ready=1
          break
        fi
        sleep 0.25
      done
      timeout 10 docker logs "$IMAGE_NAME" >"$TMP_DIR/image-log.txt" 2>&1
      if [[ "$ready" != 1 ]] || ! grep -q "listening on" "$TMP_DIR/image-log.txt"; then
        echo "FAIL: the container did not start (${round} start)" >&2
        tail -n 20 "$TMP_DIR/image-log.txt" "$TMP_DIR/image-check.txt" >&2
        exit 1
      fi
      if [[ "$round" == first ]]; then timeout 30 docker restart -t 5 "$IMAGE_NAME" >/dev/null; fi
    done
    echo "[deploy-gate] the container starts, opens its database and starts again"
  fi
fi

echo "[deploy-gate] PASS"
