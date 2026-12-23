#!/usr/bin/env bash

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"
# shellcheck source=tests/say-why.sh
source tests/say-why.sh

if ! command -v everystate >/dev/null 2>&1; then
  if [[ "${REQUIRE_GATE_DEPS:-0}" == "1" ]]; then
    echo "FATAL: missing gate dependency: everystate (REQUIRE_GATE_DEPS=1)" >&2
    exit 2
  fi
  echo "SKIP: everystate not installed; get it from https://github.com/mattzcarey/everystate/releases (set REQUIRE_GATE_DEPS=1 to require)"
  exit 0
fi

TMP_TRACE_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_TRACE_DIR"' EXIT
GATE_FILES="$TMP_TRACE_DIR"

run_spec_pair() {
  local name="$1"
  local tla="$2"
  local cfg="$3"
  local broken_cfg="$4"

  echo "[specs-gate] checking positive model: ${name}..."
  everystate -config "$cfg" "$tla"

  echo "[specs-gate] checking negative control (must fail with exit 12): ${name}..."
  set +e
  everystate -config "$broken_cfg" "$tla" >"$TMP_TRACE_DIR/control.txt" 2>&1
  local rc=$?
  set -e
  if [[ "$rc" -ne 12 ]]; then
    echo "FAIL: broken control ${broken_cfg} exited ${rc}, expected 12 (invariant violation)" >&2
    tail -n 25 "$TMP_TRACE_DIR/control.txt" >&2
    exit 1
  fi
}

run_spec_pair \
  "SpoolCheckpointDedup" \
  "specs/spool/SpoolCheckpointDedup.tla" \
  "specs/spool/SpoolCheckpointDedup.cfg" \
  "specs/spool/SpoolCheckpointDedup_broken.cfg"

run_spec_pair \
  "TokenRevocationRace" \
  "specs/auth/TokenRevocationRace.tla" \
  "specs/auth/TokenRevocationRace.cfg" \
  "specs/auth/TokenRevocationRace_broken.cfg"

run_spec_pair \
  "RedactionFailClosedGate" \
  "specs/redact/RedactionFailClosedGate.tla" \
  "specs/redact/RedactionFailClosedGate.cfg" \
  "specs/redact/RedactionFailClosedGate_broken.cfg"

CARGO_FLAGS=()
if cargo metadata --offline --locked >/dev/null 2>&1; then
  CARGO_FLAGS+=(--offline)
fi

echo "[specs-gate] generating live runtime traces from Rust integration suite..."
TAPEKEEP_CONFORM_OUT_DIR="$TMP_TRACE_DIR" \
  cargo test ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"} -p tapekeep-server --test e2e_and_conform

check_conform() {
  local name="$1"
  local trace_file="$2"
  local tla="$3"
  local forged_json="$4"

  echo "[specs-gate] checking live conformance: ${name}..."
  everystate conform -trace "$trace_file" "$tla"

  local forged="${TMP_TRACE_DIR}/forged_${name}.jsonl"
  cp "$trace_file" "$forged"
  printf '%s\n' "$forged_json" >> "$forged"

  echo "[specs-gate] checking forged trace rejection (must exit 20): ${name}..."
  set +e
  everystate conform -trace "$forged" "$tla" >"$TMP_TRACE_DIR/control.txt" 2>&1
  local rc=$?
  set -e
  if [[ "$rc" -ne 20 ]]; then
    echo "FAIL: forged trace for ${name} exited ${rc}, expected 20 (conformance mismatch)" >&2
    tail -n 25 "$TMP_TRACE_DIR/control.txt" >&2
    exit 1
  fi
}

check_conform \
  "SpoolCheckpointDedup" \
  "${TMP_TRACE_DIR}/spool_live.jsonl" \
  "specs/spool/SpoolCheckpointDedup.tla" \
  '{"action":"ServerCommitIdempotent","params":[1],"state":{"serverCommitted":[1,2,3]}}'

check_conform \
  "TokenRevocationRace" \
  "${TMP_TRACE_DIR}/auth_revocation_live.jsonl" \
  "specs/auth/TokenRevocationRace.tla" \
  '{"action":"DbTxExecute","params":["t1"],"state":{"committedAfterRev":["t1"],"auditDenies":0}}'

check_conform \
  "RedactionFailClosedGate" \
  "${TMP_TRACE_DIR}/redact_live.jsonl" \
  "specs/redact/RedactionFailClosedGate.tla" \
  '{"action":"CaptureEvent","params":[true],"state":{"spool":[{"id":2,"hasRawSecret":true,"proofValid":false}]}}'

echo "[specs-gate] PASS (3/3 models, 3/3 negative controls, 3/3 live conform, 3/3 forged controls)"
