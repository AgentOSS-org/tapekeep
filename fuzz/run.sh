#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "Usage: bash fuzz/run.sh <target> [seconds, 300 if left out] [libFuzzer options]"
    echo "Targets:" $(cd "$(dirname "$0")/fuzz_targets" && ls | sed 's/\.rs$//')
}

here="$(cd "$(dirname "$0")" && pwd)"
target="${1:-}"
seconds="${2:-300}"
if [ ! -f "$here/fuzz_targets/$target.rs" ]; then usage >&2; exit 2; fi
shift; [ "$#" -eq 0 ] || shift
command -v cargo-fuzz >/dev/null || { echo "Install it first: cargo +nightly install cargo-fuzz --locked" >&2; exit 2; }

# why: the readers get real files, and in memory these take no wear and little time
tmp="$(mktemp -d "$([ -w /dev/shm ] && echo /dev/shm || echo "${TMPDIR:-/tmp}")/tapekeep-fuzz.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/files" "$tmp/home"

# why: the names of fields are taken from the readers themselves, so a new field is tried without a list to keep up
grep -hoE '"[$A-Za-z<][A-Za-z0-9_$./:<>-]{1,40}"' "$here"/../crates/tapekeep-harnesses/src/*.rs | sort -u |
    sed -E 's/^"(.*)"$/"\1"\n"\\"\1\\""/' > "$tmp/words.dict"
# why: the largest numbers and a letter of several bytes, which random changes hardly ever make
cat >> "$tmp/words.dict" <<'WORDS'
"9223372036854775807"
"-9223372036854775808"
"18446744073709551615"
"99999999999999999999"
"1e308"
"\xc3\xa9"
"\xf0\x9f\x98\x80"
WORDS

corpus="$here/corpus/$target"
mkdir -p "$corpus"
cd "$here"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
# why: one input may take 5 seconds and 1 GB; ordinary ones take under a millisecond, so more is a hang or a leak
TMPDIR="$tmp/files" HOME="$tmp/home" cargo +nightly fuzz run --sanitizer none "$target" "$corpus" seeds/shared "seeds/$target" -- \
    -max_total_time="$seconds" -timeout=5 -rss_limit_mb=1024 -max_len=32768 -dict="$tmp/words.dict" \
    -print_final_stats=1 "$@"
