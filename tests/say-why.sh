# why: under `set -e` a failed grep ends a gate without a word, and CI then shows only rc=1
gate_say_why() {
  local rc="$1" codes="$2" cmd="$3" line="${BASH_LINENO[0]}" script="${BASH_SOURCE[1]##*/}" file
  # why: this also runs where a script has turned `set -e` off, and in subshells whose caller reports the same failure
  if [[ $- != *e* ]] || ((BASH_SUBSHELL > 0)); then
    return 0
  fi
  trap - ERR
  echo "FAIL: ${script} line ${line}: exit ${rc} from: ${cmd%%$'\n'*}" >&2
  if [[ "$codes" == *" "* ]]; then
    echo "  exit codes in the pipe: ${codes}" >&2
  fi
  while IFS=$'\t' read -r _ _ file; do
    echo "  -- last lines of ${file#"$GATE_FILES"/}:" >&2
    tail -n 25 "$file" | cut -c1-400 | sed -E 's/tk_[a-z]+_[A-Za-z0-9_-]+/tk_.../g; s/^/  | /' >&2
  done < <(find "$GATE_FILES" -maxdepth 3 -type f -size +0 \
    \( -name '*.txt' -o -name '*.log' -o -name '*.json' -o -name '*.out' -o -name '*.err' \) \
    -exec stat -c '%.9Y %n' {} + 2>/dev/null |
    while read -r changed file; do
      named=0
      if [[ "$cmd" == *"${file##*/}"* ]]; then named=1; fi
      printf '%s\t%s\t%s\n' "$named" "$changed" "$file"
    done | sort -rn -k1,1 -k2,2 | head -n 3)
}

GATE_FILES=/dev/null
set -E
trap 'gate_say_why "$?" "${PIPESTATUS[*]}" "$BASH_COMMAND"' ERR
