#!/usr/bin/env bash

set -euo pipefail

tk_die() {
  echo "error: $*" >&2
  exit 1
}

tk_validate_port() {
  local p="${1:-}"
  if [[ -z "$p" || ! "$p" =~ ^[0-9]+$ ]] || (( p < 1 || p > 65535 )); then
    echo "error: invalid port '${p}' (expected integer 1..65535)" >&2
    exit 1
  fi
}

tk_validate_listen() {
  local host="${1:-}"
  if [[ -z "$host" || "$host" =~ [[:space:]] ]]; then
    tk_die "invalid listen host '${host}'"
  fi
}

tk_sha256_file() {
  sha256sum "$1" | awk '{print $1}'
}

tk_sha256_str() {
  printf '%s' "$1" | sha256sum | awk '{print $1}'
}

tk_probe_health() {
  local host="$1"
  local port="$2"
  local expected_service="$3"
  local expected_pid="${4:-}"
  local expected_sha="${5:-}"
  python3 - "$host" "$port" "$expected_service" "$expected_pid" "$expected_sha" <<'PY'
import json, sys, urllib.request

host, port, svc, exp_pid, exp_sha = sys.argv[1:6]
probe_host = "127.0.0.1" if host in ("0.0.0.0", "::", "") else host
url = f"http://{probe_host}:{port}/healthz"
try:
    with urllib.request.urlopen(url, timeout=1.5) as r:
        if r.status != 200:
            sys.exit(1)
        data = json.loads(r.read().decode("utf-8"))
except Exception:
    sys.exit(1)

if data.get("ok") is not True:
    sys.exit(1)
if data.get("service") != svc:
    sys.exit(1)
if exp_pid and str(data.get("pid")) != exp_pid:
    sys.exit(1)
if exp_sha and data.get("binary_sha256") != exp_sha:
    sys.exit(1)
sys.exit(0)
PY
}

tk_check_port_free() {
  local host="$1"
  local port="$2"
  python3 - "$host" "$port" <<'PY'
import socket, sys

host = sys.argv[1]
port = int(sys.argv[2])

targets = []
if host not in ("0.0.0.0", "::"):
    targets.append(("0.0.0.0", port))
targets.append((host, port))

for bind_host, bind_port in targets:
    family = socket.AF_INET6 if ":" in bind_host else socket.AF_INET
    s = socket.socket(family, socket.SOCK_STREAM)
    try:
        # Explicitly disable SO_REUSEADDR so wildcard/loopback collisions are caught.
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 0)
        s.bind((bind_host, bind_port))
    except OSError as exc:
        print(f"port {bind_port} occupied on {bind_host} ({exc})", file=sys.stderr)
        sys.exit(2)
    finally:
        s.close()
sys.exit(0)
PY
}

tk_pid_alive() {
  local pid="${1:-}"
  [[ -n "$pid" && "$pid" =~ ^[0-9]+$ ]] || return 1
  kill -0 "$pid" 2>/dev/null || return 1
  if [[ -r "/proc/${pid}/stat" ]]; then
    # why: in minimal PID namespaces without a reaping PID 1, an exited daemon stays in state Z
    local state
    state="$(sed -n 's/.*) \([A-Za-z]\).*/\1/p' "/proc/${pid}/stat" 2>/dev/null || true)"
    [[ "$state" != "Z" && "$state" != "X" ]] || return 1
  fi
  return 0
}

tk_read_tracked_pid() {
  local pid_file="$1"
  if [[ -f "$pid_file" ]]; then
    local pid
    pid="$(tr -dc '0-9' < "$pid_file" 2>/dev/null || true)"
    if tk_pid_alive "$pid"; then
      printf '%s\n' "$pid"
      return 0
    fi
  fi
  return 1
}

tk_stop_pid() {
  local pid="$1"
  local label="${2:-service}"
  if ! tk_pid_alive "$pid"; then
    return 0
  fi
  kill -TERM "$pid" 2>/dev/null || true
  local i
  for i in $(seq 1 50); do
    if ! tk_pid_alive "$pid"; then
      return 0
    fi
    sleep 0.1
  done
  echo "warning: ${label} (pid ${pid}) did not exit on SIGTERM; sending SIGKILL" >&2
  kill -KILL "$pid" 2>/dev/null || true
  for i in $(seq 1 20); do
    if ! tk_pid_alive "$pid"; then
      return 0
    fi
    sleep 0.1
  done
}

tk_stop_service() {
  local state_dir="$1"
  local service_name="$2"
  local pid_file="${state_dir}/run.pid"
  mkdir -p "$state_dir"
  exec 9>"${state_dir}/deploy.lock"
  flock -x 9
  local pid=""
  if pid="$(tk_read_tracked_pid "$pid_file")"; then
    tk_stop_pid "$pid" "$service_name"
    rm -f "$pid_file"
    echo "${service_name}: stopped pid ${pid}"
  else
    rm -f "$pid_file"
    echo "${service_name}: not running"
  fi
}

tk_wait_health() {
  local host="$1"
  local port="$2"
  local service_name="$3"
  local child_pid="$4"
  local expected_sha="$5"
  local timeout_s="${6:-15}"
  local deadline=$(( $(date +%s) + timeout_s ))
  while (( $(date +%s) <= deadline )); do
    if ! tk_pid_alive "$child_pid"; then
      return 1
    fi
    if tk_probe_health "$host" "$port" "$service_name" "$child_pid" "$expected_sha"; then
      return 0
    fi
    sleep 0.15
  done
  return 1
}

tk_launch_detached() {
  local bin="$1"
  local log_file="$2"
  shift 2
  nohup "$bin" "$@" >>"$log_file" 2>&1 < /dev/null 9>&- &
  echo $!
}

tk_deploy_service() {
  local repo_root="$1"
  local service_name="$2"
  local cargo_pkg="$3"
  local state_dir="$4"
  local listen_host="$5"
  local port="$6"
  local dry_run="$7"
  local foreground="$8"
  local no_build="$9"
  local override_bin="${10}"
  local config_salt="${11}"
  shift 11
  local run_args=("$@")

  tk_validate_listen "$listen_host"
  tk_validate_port "$port"
  mkdir -p "$state_dir/releases"

  local pid_file="${state_dir}/run.pid"
  local fp_file="${state_dir}/run.fingerprint"
  local log_file="${state_dir}/service.log"
  local current_link="${state_dir}/current"

  exec 9>"${state_dir}/deploy.lock"
  flock -x 9

  local existing_pid=""
  local own_port_active=0
  if existing_pid="$(tk_read_tracked_pid "$pid_file")"; then
    if tk_probe_health "$listen_host" "$port" "$service_name" "$existing_pid" ""; then
      own_port_active=1
    fi
  fi

  if (( own_port_active == 0 )); then
    if ! tk_check_port_free "$listen_host" "$port"; then
      echo "error: refusing to start ${service_name}: ${listen_host}:${port} is occupied by a foreign listener (untouched)" >&2
      exit 2
    fi
  fi

  local src_bin=""
  if [[ -n "$override_bin" ]]; then
    [[ -x "$override_bin" ]] || tk_die "--binary '${override_bin}' does not exist or is not executable"
    src_bin="$override_bin"
  else
    src_bin="${repo_root}/target/release/${service_name}"
    if (( dry_run == 0 && no_build == 0 )); then
      (
        cd "$repo_root"
        if ! cargo build --release --offline -p "$cargo_pkg" --bin "$service_name" >/dev/null 2>&1; then
          cargo build --release -p "$cargo_pkg" --bin "$service_name"
        fi
      )
    elif (( dry_run == 0 )) && [[ ! -x "$src_bin" ]]; then
      tk_die "--no-build specified but '${src_bin}' does not exist"
    fi
  fi

  local bin_sha="unbuilt"
  if [[ -x "$src_bin" ]]; then
    bin_sha="$(tk_sha256_file "$src_bin")"
  fi
  local fingerprint
  fingerprint="$(tk_sha256_str "${service_name}|${bin_sha}|${listen_host}:${port}|${config_salt}|${run_args[*]}")"

  if (( dry_run == 1 )); then
    cat <<EOF
[dry-run] service=${service_name}
[dry-run] listen=${listen_host}:${port}
[dry-run] state_dir=${state_dir}
[dry-run] source_bin=${src_bin} (sha256=${bin_sha})
[dry-run] fingerprint=${fingerprint}
[dry-run] args=${run_args[*]}
[dry-run] port_preflight=ok
EOF
    return 0
  fi

  if (( own_port_active == 1 && foreground == 0 )) && [[ -f "$fp_file" ]]; then
    local prev_fp
    prev_fp="$(cat "$fp_file" 2>/dev/null || true)"
    if [[ "$prev_fp" == "$fingerprint" ]] && tk_probe_health "$listen_host" "$port" "$service_name" "$existing_pid" "$bin_sha"; then
      echo "${service_name}: already running healthy release (pid=${existing_pid}, sha256=${bin_sha:0:12}, listen=${listen_host}:${port})"
      return 0
    fi
  fi

  local rel_id="${bin_sha:0:12}-$(date -u +%Y%m%dT%H%M%SZ)-$$"
  local rel_dir="${state_dir}/releases/${rel_id}"
  mkdir -p "$rel_dir"
  local staged_bin="${rel_dir}/${service_name}"
  cp -f "$src_bin" "$staged_bin"
  chmod 0755 "$staged_bin"
  printf '%s\n' "$bin_sha" > "${rel_dir}/binary.sha256"
  printf '%s\n' "$fingerprint" > "${rel_dir}/fingerprint"
  printf '%q ' "${run_args[@]}" > "${rel_dir}/args.sh"
  printf '\n' >> "${rel_dir}/args.sh"

  local prev_rel=""
  if [[ -L "$current_link" ]]; then
    prev_rel="$(readlink -f "$current_link" 2>/dev/null || true)"
  fi

  if (( foreground == 1 )); then
    if [[ -n "$existing_pid" ]]; then
      tk_stop_pid "$existing_pid" "$service_name"
      rm -f "$pid_file"
    fi
    ln -sfn "$rel_dir" "${current_link}.tmp.$$"
    mv -Tf "${current_link}.tmp.$$" "$current_link"
    exec 9>&-
    exec "$staged_bin" "${run_args[@]}"
  fi

  # why: foreign-listener preflight (without SO_REUSEADDR) already ran above when own_port_active=0;
  if [[ -n "$existing_pid" ]]; then
    tk_stop_pid "$existing_pid" "$service_name"
    rm -f "$pid_file"
  fi

  local child_pid
  child_pid="$(tk_launch_detached "$staged_bin" "$log_file" "${run_args[@]}")"
  local health_timeout="${TAPEKEEP_HEALTH_TIMEOUT:-12}"

  if tk_wait_health "$listen_host" "$port" "$service_name" "$child_pid" "$bin_sha" "$health_timeout"; then
    ln -sfn "$rel_dir" "${current_link}.tmp.$$"
    mv -Tf "${current_link}.tmp.$$" "$current_link"
    printf '%s\n' "$child_pid" > "$pid_file"
    printf '%s\n' "$fingerprint" > "$fp_file"
    echo "${service_name}: deployed release ${rel_id} (pid=${child_pid}, listen=http://${listen_host}:${port}, sha256=${bin_sha:0:12})"
    return 0
  fi

  echo "error: ${service_name} release ${rel_id} failed /healthz check; rolling back" >&2
  tk_stop_pid "$child_pid" "$service_name"

  if [[ -n "$prev_rel" && -x "${prev_rel}/${service_name}" && -f "${prev_rel}/args.sh" ]]; then
    local prev_sha
    prev_sha="$(cat "${prev_rel}/binary.sha256" 2>/dev/null || tk_sha256_file "${prev_rel}/${service_name}")"
    local prev_args=()
    # shellcheck disable=SC1090
    eval "prev_args=( $(cat "${prev_rel}/args.sh") )"
    local rb_pid
    rb_pid="$(tk_launch_detached "${prev_rel}/${service_name}" "$log_file" "${prev_args[@]}")"
    if tk_wait_health "$listen_host" "$port" "$service_name" "$rb_pid" "$prev_sha" "$health_timeout"; then
      printf '%s\n' "$rb_pid" > "$pid_file"
      if [[ -f "${prev_rel}/fingerprint" ]]; then
        cp -f "${prev_rel}/fingerprint" "$fp_file"
      fi
      echo "${service_name}: rolled back cleanly to previous release $(basename "$prev_rel") (pid=${rb_pid})" >&2
    else
      tk_stop_pid "$rb_pid" "$service_name"
      echo "error: rollback release $(basename "$prev_rel") also failed healthz" >&2
    fi
  fi
  exit 1
}
