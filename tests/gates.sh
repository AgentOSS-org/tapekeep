#!/usr/bin/env bash

# why: a suite runner sources this file with its own arguments and runs each check separately.
if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
  GATES=(
    "fmt|bash tests/gates.sh fmt"
    "clippy|bash tests/gates.sh clippy"
    "tapekeep|REQUIRE_GATE_DEPS=1 bash tests/gates.sh tapekeep"
    "postgres|REQUIRE_GATE_DEPS=1 bash tests/gates.sh postgres"
    "specs|REQUIRE_GATE_DEPS=1 bash tests/gates.sh specs"
    "deploy|REQUIRE_GATE_DEPS=1 bash tests/gates.sh deploy"
    "ttfv-soak|REQUIRE_GATE_DEPS=1 bash tests/gates.sh ttfv-soak"
  )
  declare -A CARGO_GATE=([clippy]=- [tapekeep]=- [postgres]=- [specs]=- [deploy]=- [ttfv-soak]=-)
  declare -A GATE_WEIGHT=([clippy]=2 [tapekeep]=4 [postgres]=4 [specs]=2 [deploy]=2 [ttfv-soak]=2)
  IMPACTED_RUNS=(fmt clippy tapekeep postgres specs deploy ttfv-soak)
  SMOKE_ALWAYS=(fmt)
  SMOKE_MAPPED=(clippy tapekeep)
  SMOKE_COMPILE=(tapekeep)
  gate_always() { add fmt; }
  gate_map() {
    case "$f" in
      *) add clippy tapekeep postgres specs deploy ttfv-soak ;;
    esac
  }
  return 0
fi

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 2

command_for() {
  case "$1" in
    fmt) echo "cargo fmt --all -- --check" ;;
    clippy) echo "cargo clippy --workspace --all-targets --locked -- -D warnings" ;;
    tapekeep) echo "bash tests/tapekeep-gate.sh" ;;
    postgres) echo "bash tests/postgres-gate.sh" ;;
    specs) echo "bash tests/specs-gate.sh" ;;
    deploy) echo "bash tests/deploy-gate.sh" ;;
    ttfv-soak) echo "bash tests/ttfv-and-soak-gate.sh" ;;
    *) return 1 ;;
  esac
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  cat <<'EOF'
Usage: ./tests/gates.sh [check...]
Checks: fmt clippy tapekeep postgres specs deploy ttfv-soak (default: all of them)
Set REQUIRE_GATE_DEPS=1 to make a missing tool a failure instead of a skip.
EOF
  exit 0
fi

names=("$@")
[[ ${#names[@]} -gt 0 ]] || names=(fmt clippy tapekeep postgres specs deploy ttfv-soak)
for name in "${names[@]}"; do
  command_for "$name" >/dev/null || { echo "unknown check: $name (fmt clippy tapekeep postgres specs deploy ttfv-soak)" >&2; exit 2; }
done

log="$(mktemp)"
trap 'rm -f "$log"' EXIT
summary=() failed=0
for name in "${names[@]}"; do
  read -ra cmd <<<"$(command_for "$name")"
  echo "== $name: ${cmd[*]}"
  if ! "${cmd[@]}" 2>&1 | tee "$log"; then
    summary+=("FAIL  $name")
    failed=1
  elif grep -q '^SKIP:' "$log"; then
    summary+=("SKIP  $name ($(grep -m1 '^SKIP:' "$log"))")
  else
    summary+=("PASS  $name")
  fi
done
printf '%s\n' "" "${summary[@]}"
exit "$failed"
