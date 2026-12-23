#!/bin/sh
# why: strict POSIX sh detached-signature-verified 1-line installer pulling from https://get.tapekeep.dev
set -eu

SLUG="tapekeep"
DOMAIN="tapekeep.dev"
BASE_URL="https://get.tapekeep.dev"
SIGNER_IDENTITY="release@agentoss.org"
SIGN_NAMESPACE="agentoss-release"
# why: pin primary YubiKey release public key so untrusted mirrors can never forge releases
ALLOWED_SIGNERS_CONTENT='release@agentoss.org namespaces="agentoss-release" ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBMrdSYLBZWaQgO4WOl00abt04bTMEe2we2Z8uOQH/rYv/XVSTiK42z2TlhLn3ZYpcekBecAFqTJuVkOJ5JvOvLU=
release@agentoss.org namespaces="agentoss-release" ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBPgbvJxlLB1rXyDaTJ2s2CBWQrOzMBv7tqCkdUP9Eo9whoEuFv6HIR+iTS2xruaj7oGCwD0fZz81Mxs/HSFnjiM='

VERSION="latest"
BIN_DIR="${HOME}/.local/bin"
UNINSTALL=0
PURGE_DATA=0
RUN_DEMO=1
UNIX_BINS="tapekeep tapekeepd"

usage() {
  cat <<EOF
Usage: install.sh [options]

Install ${SLUG} from https://get.${DOMAIN} with offline OpenSSH signature and SHA-256 verification.

Options:
  --version <vX.Y.Z>  Install a specific release tag (default: latest via signed releases.json)
  --bin-dir <dir>     Installation directory (default: \$HOME/.local/bin)
  --no-run-demo       Skip the post-install quickstart output
  --uninstall         Remove what this installer put in place (exit 1 if anything unproven was kept)
  --purge-data        With --uninstall, also remove Tapekeep's own config and archive files
  -h, --help          Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      [ "$#" -ge 2 ] && [ -n "$2" ] || { printf 'error: --version requires a non-empty value\n' >&2; exit 2; }
      VERSION="$2"
      shift 2
      ;;
    --bin-dir)
      [ "$#" -ge 2 ] && [ -n "$2" ] || { printf 'error: --bin-dir requires a non-empty value\n' >&2; exit 2; }
      BIN_DIR="$2"
      shift 2
      ;;
    --no-run-demo)
      RUN_DEMO=0
      shift
      ;;
    --uninstall)
      UNINSTALL=1
      shift
      ;;
    --purge-data)
      PURGE_DATA=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf 'error: unknown option: %s\n' "$1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

RECEIPT="${BIN_DIR}/.${SLUG}-receipt"
CFG_ROOT="${XDG_CONFIG_HOME:-${HOME}/.config}"
STATE_ROOT="${XDG_STATE_HOME:-${HOME}/.local/state}"

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{ print $1 }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{ print $1 }'
  else
    printf 'error: neither sha256sum nor shasum found\n' >&2
    return 1
  fi
}

present() { [ -e "$1" ] || [ -L "$1" ]; }

# why: a matching name proves nothing, so a binary is ours only when the receipt lists its exact digest
owned_bin() {
  [ -f "${BIN_DIR}/$1" ] && [ ! -L "${BIN_DIR}/$1" ] && [ -f "$RECEIPT" ] && [ ! -L "$RECEIPT" ] || return 1
  owned_sha="$(sha256_of "${BIN_DIR}/$1")" || return 1
  awk -v f="$1" -v h="$owned_sha" '$1 == h && $2 == f { ok = 1 } END { exit !ok }' "$RECEIPT"
}

KEPT=0
REMOVED=0
keep() {
  printf 'Kept %s (%s)\n' "$1" "$2" >&2
  KEPT=1
}
drop() {
  rm -f "$1"
  printf 'Removed %s\n' "$1"
  REMOVED=1
}

# why: a service file is ours only when Tapekeep wrote it for a binary in BIN_DIR that is ours or already gone
owned_service() {
  [ -f "$1" ] && [ ! -L "$1" ] && grep -Fq "$3" "$1" || return 1
  if present "${BIN_DIR}/$2" && ! owned_bin "$2"; then
    return 1
  fi
  bin_real="$(cd "$BIN_DIR" 2>/dev/null && pwd -P)" || bin_real="$BIN_DIR"
  # why: `tapekeep` writes these characters in another way in a systemd file and in a plist
  for svc_dir in "$BIN_DIR" "$bin_real"; do
    in_unit="$(printf '%s' "${svc_dir}/$2" | sed 's/[\\"]/\\&/g; s/%/%%/g')"
    in_plist="$(printf '%s' "${svc_dir}/$2" | sed 's/&/\&amp;/g; s/</\&lt;/g; s/>/\&gt;/g')"
    if grep -Fq "ExecStart=${svc_dir}/$2 " "$1" || grep -Fq "ExecStart=\"${in_unit}\" " "$1" || grep -Fq "<string>${in_plist}</string>" "$1"; then
      return 0
    fi
  done
  return 1
}

remove_unit() {
  unit_path="${CFG_ROOT}/systemd/user/$1"
  present "$unit_path" || return 0
  if ! owned_service "$unit_path" "$2" "Description=Tapekeep "; then
    keep "$unit_path" "not written by this install"
    return 0
  fi
  if command -v systemctl >/dev/null 2>&1; then
    systemctl --user disable --now "$1" >/dev/null 2>&1 || true
  fi
  drop "$unit_path"
  if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload >/dev/null 2>&1 || true
  fi
}

remove_agent() {
  agent_path="${HOME}/Library/LaunchAgents/$1.plist"
  present "$agent_path" || return 0
  if ! owned_service "$agent_path" "$2" "<string>$1</string>"; then
    keep "$agent_path" "not written by this install"
    return 0
  fi
  if command -v launchctl >/dev/null 2>&1; then
    launchctl unload -w "$agent_path" >/dev/null 2>&1 || true
  fi
  drop "$agent_path"
}

remove_completion() {
  [ -f "$1" ] && [ ! -L "$1" ] || return 0
  if [ "$(head -n 1 "$1")" = "$2" ]; then
    drop "$1"
  else
    keep "$1" "not generated by ${SLUG} completions"
  fi
}

# why: the marker file goes last so an interrupted purge can prove ownership again on the next run
purge_dir() {
  purge_root="$1"
  marker="$2"
  marker_re="$3"
  shift 3
  present "$purge_root" || return 0
  if [ -L "$purge_root" ] || [ ! -d "$purge_root" ]; then
    keep "$purge_root" "not a plain directory"
    return 0
  fi
  if [ -L "${purge_root}/${marker}" ] || ! grep -Eq "$marker_re" "${purge_root}/${marker}" 2>/dev/null; then
    keep "$purge_root" "no ${SLUG} ${marker} inside, so it may not be ours"
    return 0
  fi
  for pattern in "$@"; do
    for item in "${purge_root}/"$pattern; do
      if [ -f "$item" ] || [ -L "$item" ]; then
        rm -f "$item"
      fi
    done
  done
  if [ -d "${purge_root}/spool" ] && [ ! -L "${purge_root}/spool" ]; then
    rmdir "${purge_root}/spool" 2>/dev/null || true
  fi
  rm -f "${purge_root}/${marker}"
  if rmdir "$purge_root" 2>/dev/null; then
    printf 'Purged %s\n' "$purge_root"
    REMOVED=1
  else
    keep "$purge_root" "${SLUG} data removed, files it did not create remain"
  fi
}

uninstall() {
  cli_owned=0
  owned_bin "$SLUG" && cli_owned=1
  if [ "$cli_owned" -eq 1 ]; then
    "${BIN_DIR}/${SLUG}" down >/dev/null 2>&1 || true
  fi

  remove_unit "${SLUG}-watch.service" "$SLUG"
  remove_unit "${SLUG}d.service" "${SLUG}d"
  remove_agent "org.agentoss.${SLUG}.watch" "$SLUG"
  remove_agent "org.agentoss.${SLUG}.daemon" "${SLUG}d"

  if [ "$cli_owned" -eq 1 ]; then
    remove_completion "${HOME}/.local/share/bash-completion/completions/${SLUG}" "_${SLUG}_completions() {"
    remove_completion "${HOME}/.local/share/zsh/site-functions/_${SLUG}" "#compdef ${SLUG}"
    remove_completion "${HOME}/.config/fish/completions/${SLUG}.fish" "complete -c ${SLUG} -f"
  fi

  bins_left=0
  for bin in $UNIX_BINS; do
    present "${BIN_DIR}/${bin}" || continue
    if owned_bin "$bin"; then
      drop "${BIN_DIR}/${bin}"
    else
      bins_left=1
      keep "${BIN_DIR}/${bin}" "not installed by install.sh, or changed since; delete it yourself if you want it gone"
    fi
  done
  if [ "$bins_left" -eq 0 ] && [ -f "$RECEIPT" ]; then
    rm -f "$RECEIPT"
  fi

  if [ "$PURGE_DATA" -eq 1 ]; then
    purge_dir "${CFG_ROOT}/${SLUG}" config.toml '^client_id = "cli_[0-9A-Za-z]+"' redact.toml traceignore 'config.toml.new-*'
    purge_dir "${STATE_ROOT}/${SLUG}" redact-placeholder.key '^[0-9a-f]{64}$' \
      allowlist-stops.json 'amp-chats*' 'client.db*' closed-folders.json collector.lock import.lock 'local-archive.db*' last-poll-errors.json tapekeepd.log tapekeepd.pid traceignore-left-out.json up.lock 'spool/*.zst' 'spool/*.zst.tmp'
  else
    printf 'Left config and archive data in place (pass --purge-data to remove them).\n'
  fi

  if [ "$KEPT" -eq 1 ]; then
    printf 'Some files were kept because %s could not prove it created them.\n' "$SLUG" >&2
    return 1
  fi
  [ "$REMOVED" -eq 1 ] || printf 'Nothing to remove: no %s install found in %s.\n' "$SLUG" "$BIN_DIR"
}

if [ "$UNINSTALL" -eq 1 ]; then
  uninstall || exit 1
  exit 0
fi

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    printf 'error: required command not found: %s\n' "$1" >&2
    exit 1
  fi
}

need_cmd curl
need_cmd tar
need_cmd ssh-keygen
need_cmd awk
need_cmd sed
need_cmd install

for bin in $UNIX_BINS; do
  if present "${BIN_DIR}/${bin}" && ! owned_bin "$bin"; then
    printf 'error: %s/%s exists and was not installed by install.sh; move it away or pass --bin-dir <dir>\n' "$BIN_DIR" "$bin" >&2
    exit 1
  fi
done

OS_RAW="$(uname -s)"
ARCH_RAW="$(uname -m)"
case "${OS_RAW}:${ARCH_RAW}" in
  Linux:x86_64|Linux:amd64)   TARGET="x86_64-unknown-linux-gnu" ;;
  Linux:aarch64|Linux:arm64)  TARGET="aarch64-unknown-linux-gnu" ;;
  Darwin:arm64|Darwin:aarch64) TARGET="aarch64-apple-darwin" ;;
  Darwin:x86_64|Darwin:amd64) TARGET="x86_64-apple-darwin" ;;
  *)
    printf 'error: unsupported platform %s/%s (see https://get.%s for all options)\n' "$OS_RAW" "$ARCH_RAW" "$DOMAIN" >&2
    exit 1
    ;;
esac

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/${SLUG}.XXXXXX")"
cleanup() {
  rm -rf "$WORK_DIR"
  for bin in $UNIX_BINS; do
    rm -f "${BIN_DIR}/.${bin}.install.$$"
  done
  rm -f "${RECEIPT}.$$"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

printf '%s\n' "$ALLOWED_SIGNERS_CONTENT" > "${WORK_DIR}/allowed_signers"

if [ "$VERSION" = "latest" ]; then
  curl -fsSL --proto '=https' --tlsv1.2 "${BASE_URL}/releases.json" -o "${WORK_DIR}/releases.json"
  curl -fsSL --proto '=https' --tlsv1.2 "${BASE_URL}/releases.json.sig" -o "${WORK_DIR}/releases.json.sig"
  ssh-keygen -Y verify \
    -f "${WORK_DIR}/allowed_signers" \
    -I "$SIGNER_IDENTITY" \
    -n "$SIGN_NAMESPACE" \
    -s "${WORK_DIR}/releases.json.sig" \
    < "${WORK_DIR}/releases.json" >/dev/null
  VERSION="$(sed -n 's/.*"latest"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "${WORK_DIR}/releases.json" | head -n 1)"
  if [ -z "$VERSION" ]; then
    printf 'error: signed releases.json did not specify latest version\n' >&2
    exit 1
  fi
fi
case "$VERSION" in
  v*) ;;
  *) VERSION="v${VERSION}" ;;
esac

ARCHIVE="${SLUG}-${TARGET}.tar.gz"
REL_URL="${BASE_URL}/${VERSION}"

printf 'Downloading %s (%s) from %s...\n' "$ARCHIVE" "$VERSION" "$BASE_URL"
curl -fsSL --proto '=https' --tlsv1.2 "${REL_URL}/SHA256SUMS" -o "${WORK_DIR}/SHA256SUMS"
curl -fsSL --proto '=https' --tlsv1.2 "${REL_URL}/SHA256SUMS.sig" -o "${WORK_DIR}/SHA256SUMS.sig"
curl -fsSL --proto '=https' --tlsv1.2 "${REL_URL}/${ARCHIVE}" -o "${WORK_DIR}/${ARCHIVE}"

ssh-keygen -Y verify \
  -f "${WORK_DIR}/allowed_signers" \
  -I "$SIGNER_IDENTITY" \
  -n "$SIGN_NAMESPACE" \
  -s "${WORK_DIR}/SHA256SUMS.sig" \
  < "${WORK_DIR}/SHA256SUMS" >/dev/null

EXPECTED_SHA="$(awk -v f="$ARCHIVE" '$2 == f || $2 == ("*" f) { print $1; exit }' "${WORK_DIR}/SHA256SUMS")"
if [ -z "$EXPECTED_SHA" ]; then
  printf 'error: %s not listed in signed SHA256SUMS\n' "$ARCHIVE" >&2
  exit 1
fi

ACTUAL_SHA="$(sha256_of "${WORK_DIR}/${ARCHIVE}")"
if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
  printf 'error: SHA-256 mismatch for %s (expected %s, got %s)\n' "$ARCHIVE" "$EXPECTED_SHA" "$ACTUAL_SHA" >&2
  exit 1
fi

mkdir -p "${WORK_DIR}/unpack" "$BIN_DIR"
tar -xzf "${WORK_DIR}/${ARCHIVE}" -C "${WORK_DIR}/unpack"

if [ ! -f "${WORK_DIR}/unpack/${SLUG}" ]; then
  printf 'error: primary binary %s missing from %s\n' "$SLUG" "$ARCHIVE" >&2
  exit 1
fi

write_receipt() {
  {
    printf '# %s-receipt v1 %s\n' "$SLUG" "$VERSION"
    cat "$@"
  } > "${RECEIPT}.$$"
  mv -f "${RECEIPT}.$$" "$RECEIPT"
}

: > "${WORK_DIR}/new"
: > "${WORK_DIR}/old"
if [ -f "$RECEIPT" ]; then
  sed '/^#/d' "$RECEIPT" > "${WORK_DIR}/old"
fi
for bin in $UNIX_BINS; do
  if [ -f "${WORK_DIR}/unpack/${bin}" ]; then
    printf '%s  %s\n' "$(sha256_of "${WORK_DIR}/unpack/${bin}")" "$bin" >> "${WORK_DIR}/new"
  fi
done
# why: listing old and new digests before the swap keeps every binary provably ours if the install is interrupted
write_receipt "${WORK_DIR}/old" "${WORK_DIR}/new"
for bin in $UNIX_BINS; do
  if [ -f "${WORK_DIR}/unpack/${bin}" ]; then
    install -m 0755 "${WORK_DIR}/unpack/${bin}" "${BIN_DIR}/.${bin}.install.$$"
    mv -f "${BIN_DIR}/.${bin}.install.$$" "${BIN_DIR}/${bin}"
  fi
done
write_receipt "${WORK_DIR}/new"

printf 'Verified OpenSSH signature + SHA-256 and installed %s %s into %s\n' "$SLUG" "$VERSION" "$BIN_DIR"

# why: $SHELL is only the login shell, and many people start fish or zsh from inside it
user_shell() {
  shell_name="$(ps -p "$PPID" -o comm= 2>/dev/null | sed 's/^-//; s,.*/,,; s/[[:space:]]*$//')" || shell_name=""
  case "$shell_name" in
    bash|zsh|fish) ;;
    *) shell_name="$(basename "${SHELL:-sh}")" ;;
  esac
  printf '%s' "$shell_name"
}

in_single_quotes() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }
for_double_quotes() { printf '%s' "$1" | sed 's/[\\"$`]/\\&/g'; }
as_word() {
  case "$1" in
    *[!A-Za-z0-9/._-]*) in_single_quotes "$1" ;;
    *) printf '%s' "$1" ;;
  esac
}

path_help() {
  path_dir="$(cd "$BIN_DIR" && pwd)"
  path_shell="$(user_shell)"
  printf '\n%s is not on your PATH, so new terminals will not find %s.\n' "$path_dir" "$SLUG"
  if [ "$path_shell" = fish ]; then
    printf 'To fix that for good, run this once in fish:\n  fish_add_path %s\n' "$(as_word "$path_dir")"
    return 0
  fi
  case "$path_shell" in
    zsh) rc_file="${ZDOTDIR:-$HOME}/.zshrc" ;;
    bash) if [ "$OS_RAW" = Darwin ]; then rc_file="${HOME}/.bash_profile"; else rc_file="${HOME}/.bashrc"; fi ;;
    *) rc_file="${HOME}/.profile" ;;
  esac
  path_line="export PATH=\"$(for_double_quotes "$path_dir"):\$PATH\""
  printf 'To fix that for good, run this once:\n'
  printf '  echo %s >> "%s"\n' "$(in_single_quotes "$path_line")" "$(for_double_quotes "$rc_file")"
  printf 'For this window, also run:\n  %s\n' "$path_line"
}

CLI_PREFIX="${SLUG}"
case ":${PATH}:" in
  *":${BIN_DIR}:"*) ;;
  *)
    CLI_PREFIX="$(as_word "${BIN_DIR}/${SLUG}")"
    path_help
    ;;
esac

if [ "$RUN_DEMO" -eq 1 ]; then
  "${BIN_DIR}/${SLUG}" --version
  printf '\nNext steps:\n'
  printf '  %s audit              # read-only local scan (0 bytes uploaded)\n' "$CLI_PREFIX"
  printf '  %s up --background    # start local vault + background watcher\n' "$CLI_PREFIX"
  printf '  %s demo               # try an ephemeral seeded team demo\n' "$CLI_PREFIX"
fi
