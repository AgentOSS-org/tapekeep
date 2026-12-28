#!/usr/bin/env bash
# Run the concurrency-bearing tests under ThreadSanitizer (-Zsanitizer=thread with -Zbuild-std).
# Requires a nightly toolchain with the rust-src component:
#   rustup toolchain install nightly --profile minimal --component rust-src
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"
# why: these point Tapekeep at the developer's own sessions, whatever HOME says
unset CLAUDE_CONFIG_DIR CODEX_HOME XDG_DATA_HOME

TOOLCHAIN="${TSAN_TOOLCHAIN:-nightly}"
TARGET="${TSAN_TARGET:-$(rustc "+${TOOLCHAIN}" -vV | awk '/^host:/ {print $2}')}"
SUPP="${REPO_ROOT}/tests/tsan.supp"

export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-Zsanitizer=thread"
export TSAN_OPTIONS="suppressions=${SUPP}:halt_on_error=1:second_deadlock_stack=1"
# why: sccache does not reliably cache -Zbuild-std sanitizer artifacts
unset RUSTC_WRAPPER

run_tsan() {
  local label="$1"
  shift
  echo "[tsan] ${label}..."
  cargo "+${TOOLCHAIN}" test --locked -Zbuild-std --target "${TARGET}" "$@"
}

# 1. Auth rate limiter (50-thread std::thread::scope barrier + lockout checks)
run_tsan "tapekeep-auth rate limiter" \
  -p tapekeep-auth --lib

# 2. SQLite reader pool and concurrent uploads (Readers / open_reader / SqliteStore::read)
run_tsan "tapekeep-store SQLite reader pool" \
  -p tapekeep-store --lib sqlite::tests::reads_finish_while_the_write_connection_is_busy
run_tsan "tapekeep-store SQLite concurrent readers and uploads" \
  -p tapekeep-store --lib sqlite::tests::many_readers_share_the_pool_while_uploads_run
run_tsan "tapekeep-store concurrent session uploads" \
  -p tapekeep-store --test both_stores uploads_over_the_same_sessions_in_any_order_do_not_block_each_other

# 3. Server sign-in limiter + Argon2id spawn_blocking pool (50 concurrent HTTP requests)
run_tsan "tapekeep-server concurrent sign-in limits" \
  -p tapekeep-server --test sign_in_limits

# 4. CLI fan-outs (audit.rs, before_sending.rs) and OTLP receiver concurrency
run_tsan "tapekeep-cli audit fan-out" \
  -p tapekeep-cli --bin tapekeep audit::tests
run_tsan "tapekeep-cli before_sending fan-out" \
  -p tapekeep-cli --bin tapekeep before_sending::tests
run_tsan "tapekeep-cli OTLP receiver concurrency" \
  -p tapekeep-cli --bin tapekeep otlp_rx::tests::an_import_next_to_the_listener_loses_nothing
run_tsan "tapekeep-cli OTLP receiver server switch" \
  -p tapekeep-cli --bin tapekeep otlp_rx::tests::telemetry_follows_a_new_server_while_it_is_received
run_tsan "tapekeep-cli OTLP receiver out-of-order spans" \
  -p tapekeep-cli --bin tapekeep otlp_rx::tests::spans_can_arrive_in_any_order_and_nothing_is_lost

echo "[tsan] PASS"
