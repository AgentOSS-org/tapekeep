#!/bin/sh
# why: strict POSIX sh detached-signature-verified 1-line installer pulling from https://get.tapekeep.dev
set -eu

# why: macOS has no parts of a second in `date`, so there a started second counts in full
now_ms() {
  now="$(date +%s%N 2>/dev/null)" || now=""
  case "$now" in
    '' | *[!0-9]*) printf '%s000' "$(date +%s 2>/dev/null || echo 0)" ;;
    *) printf '%s' "$((now / 1000000))" ;;
  esac
}
STARTED="$(now_ms)"

SLUG="tapekeep"
DOMAIN="tapekeep.dev"
BASE_URL="https://get.tapekeep.dev"
BY_HAND="https://github.com/AgentOSS-org/tapekeep/releases"
SIGNER_IDENTITY="release@agentoss.org"
SIGN_NAMESPACE="agentoss-release"
# why: pin primary YubiKey release public key so untrusted mirrors can never forge releases
ALLOWED_SIGNERS_CONTENT='release@agentoss.org namespaces="agentoss-release" ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBMrdSYLBZWaQgO4WOl00abt04bTMEe2we2Z8uOQH/rYv/XVSTiK42z2TlhLn3ZYpcekBecAFqTJuVkOJ5JvOvLU=
release@agentoss.org namespaces="agentoss-release" ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBPgbvJxlLB1rXyDaTJ2s2CBWQrOzMBv7tqCkdUP9Eo9whoEuFv6HIR+iTS2xruaj7oGCwD0fZz81Mxs/HSFnjiM='

VERSION="latest"
BIN_DIR="${HOME}/.local/bin"
OWN_BIN_DIR=0
UNINSTALL=0
PURGE_DATA=0
RUN_DEMO=1
UPDATE_TO=""
PRINT_LATEST=0
# why: `tapekeep` goes last, so an update that is stopped in between still counts as not done and runs again
UNIX_BINS="tapekeepd tapekeep"

usage() {
  cat <<EOF
Usage: install.sh [options]

Install ${SLUG} from https://get.${DOMAIN} with offline OpenSSH signature and SHA-256 verification.

Options:
  --version <vX.Y.Z>  Install a specific release tag (default: latest via signed releases.json)
  --bin-dir <dir>     Installation directory (default: \$HOME/.local/bin)
  --no-run-demo       Plain text only: no questions and no quickstart output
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
      OWN_BIN_DIR=1
      shift 2
      ;;
    --no-run-demo)
      RUN_DEMO=0
      shift
      ;;
    --print-latest)
      PRINT_LATEST=1
      RUN_DEMO=0
      shift
      ;;
    --update-to)
      [ "$#" -ge 2 ] && [ -n "$2" ] || { printf 'error: --update-to requires a non-empty value\n' >&2; exit 2; }
      UPDATE_TO="$2"
      RUN_DEMO=0
      shift 2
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

remove_unfinished() {
  for bin in $UNIX_BINS; do
    rm -f "${BIN_DIR}/.${bin}.install."*
  done
  rm -f "${RECEIPT}."*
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

in_single_quotes() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }
as_word() {
  case "$1" in
    *[!A-Za-z0-9/._-]*) in_single_quotes "$1" ;;
    *) printf '%s' "$1" ;;
  esac
}

PATH_MARK="# added by the Tapekeep installer"
for_double_quotes() { printf '%s' "$1" | sed 's/[\\"$`]/\\&/g'; }

# why: only the line that the installer marked is ours, and a copy stays until the shell's file is whole again
remove_path_line() {
  ours="export PATH=\"$(for_double_quotes "$(cd "$BIN_DIR" 2>/dev/null && pwd)"):\$PATH\" ${PATH_MARK}"
  for rc_file in "${HOME}/.bashrc" "${HOME}/.bash_profile" "${HOME}/.bash_login" "${HOME}/.profile" "${ZDOTDIR:-$HOME}/.zshrc"; do
    [ -f "$rc_file" ] && grep -Fxq "$ours" "$rc_file" || continue
    if [ -L "$rc_file" ]; then
      keep "$rc_file" "its PATH line is in a linked shell file"
      continue
    fi
    copy="${rc_file}.before-${SLUG}-uninstall"
    if present "$copy" || ! cp -p "$rc_file" "$copy" 2>/dev/null; then
      keep "$rc_file" "its PATH line could not be taken out"
      continue
    fi
    if { grep -Fxv "$ours" "$copy" || [ "$?" -eq 1 ]; } > "$rc_file"; then
      rm -f "$copy"
      printf 'Removed the PATH line from %s\n' "$rc_file"
    else
      keep "$rc_file" "its PATH line could not be taken out; the file as it was is ${copy}"
    fi
  done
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
    said="$("${BIN_DIR}/${SLUG}" down 2>&1)" || case "$said" in
      # why: a server that goes on running would lose its program and its archive
      *"could not stop the server"*)
        printf '%s\nNothing was removed.\n' "$said" >&2
        return 1
        ;;
    esac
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

  remove_unfinished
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
    remove_path_line
    rm -f "$RECEIPT"
  fi

  if [ "$PURGE_DATA" -eq 1 ]; then
    purge_dir "${CFG_ROOT}/${SLUG}" config.toml '^client_id = "cli_[0-9A-Za-z]+"' redact.toml traceignore 'config.toml.new-*'
    purge_dir "${STATE_ROOT}/${SLUG}" redact-placeholder.key '^[0-9a-f]{64}$' \
      allowlist-stops.json 'amp-chats*' chats-without-folder.json 'client.db*' closed-folders.json collector.lock flush.req import.lock 'local-archive.db*' last-update last-update-check last-poll-errors.json mcp-configs.json older-chats.json tapekeepd.log tapekeepd.pid traceignore-left-out.json up.lock update.lock watcher.lock watcher.log watcher.pid 'spool/*.zst' 'spool/*.zst.tmp'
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

# why: a system can have musl beside glibc, and Alpine's gcompat brings the loader but not enough to run these programs
has_glibc() {
  case "$(getconf GNU_LIBC_VERSION 2>/dev/null)" in glibc*) return 0 ;; esac
  for musl in /lib/ld-musl-*; do
    [ ! -e "$musl" ] || return 1
  done
  [ -e /lib64/ld-linux-x86-64.so.2 ] || [ -e /lib/ld-linux-aarch64.so.1 ]
}
if [ "$OS_RAW" = Linux ] && ! has_glibc; then
  printf 'error: %s needs a Linux with glibc, and this system has none. Alpine and other systems with musl are not supported. Nothing was installed.\n' "$SLUG" >&2
  exit 1
fi

how_to_install() {
  family=""
  if [ -r /etc/os-release ]; then
    while IFS='=' read -r key value; do
      case "$key" in ID|ID_LIKE) family="${family} ${value}" ;; esac
    done < /etc/os-release
  fi
  ssh_package="openssh-clients"
  case "$family" in
    *debian*|*ubuntu*) installer="apt install"; ssh_package="openssh-client" ;;
    *arch*) installer="pacman -S"; ssh_package="openssh" ;;
    *suse*) installer="zypper install" ;;
    *fedora*|*rhel*) installer="dnf install" ;;
    *) return 0 ;;
  esac
  packages=""
  for cmd in $1; do
    case "$cmd" in
      ssh-keygen) packages="${packages} ${ssh_package}" ;;
      awk) packages="${packages} gawk" ;;
      install) packages="${packages} coreutils" ;;
      *) packages="${packages} ${cmd}" ;;
    esac
  done
  as_root="sudo "
  [ "$(id -u 2>/dev/null)" != 0 ] || as_root=""
  printf 'To get what is missing, run this and then the install again:\n  %s%s%s\n' "$as_root" "$installer" "$packages" >&2
}

missing=""
for cmd in curl tar ssh-keygen awk sed install; do
  command -v "$cmd" >/dev/null 2>&1 || missing="${missing} ${cmd}"
done
if [ -n "$missing" ]; then
  printf 'error: required command not found:%s\n' "$missing" >&2
  how_to_install "$missing"
  exit 1
fi

for bin in $UNIX_BINS; do
  if present "${BIN_DIR}/${bin}" && ! owned_bin "$bin"; then
    printf 'error: %s/%s exists and was not installed by install.sh; move it away or pass --bin-dir <dir>\n' "$BIN_DIR" "$bin" >&2
    exit 1
  fi
done

# why: the check of a release runs this script in a person's terminal, always with --no-run-demo, and nothing may ask there
person_is_here() {
  [ "$RUN_DEMO" -eq 1 ] && [ -t 1 ] && [ -z "${CI:-}" ] && [ -z "${NO_COLOR:-}" ] || return 1
  [ "${TERM:-dumb}" != dumb ] && (: </dev/tty) 2>/dev/null
}

with_sudo() { [ -n "${SUDO_USER:-}" ] && [ "$(id -u)" -eq 0 ]; }

if person_is_here && with_sudo && [ "$OWN_BIN_DIR" -eq 0 ]; then
  printf 'error: with sudo, %s would be installed for root only. Run the same line without sudo.\n' "$SLUG" >&2
  printf 'To install it for everybody on this computer:\n  curl -fsSL %s/install.sh | sudo sh -s -- --bin-dir /usr/local/bin\n' "$BASE_URL" >&2
  exit 1
fi

# why: the download would be for nothing, and `mkdir` alone doesn't say that an earlier sudo is the usual reason
check_bin_dir() {
  there="$BIN_DIR"
  while ! present "$there"; do there="$(dirname "$there")"; done
  [ ! -d "$there" ] || [ ! -w "$there" ] || return 0
  printf "error: %s can't be written to. Nothing was installed.\n" "$there" >&2
  case "$there" in
    "$HOME"/*)
      if [ "$(ls -ldn "$there" | awk '{ print $3 }')" != "$(id -u)" ]; then
        printf 'It belongs to another user, often after an earlier sudo. To get it back:\n' >&2
        printf '  sudo chown -R "$(id -u)" ~/%s\n' "$(as_word "${there#"$HOME"/}")" >&2
      fi
      ;;
    *) printf 'Pass --bin-dir <dir> to choose another folder.\n' >&2 ;;
  esac
  exit 1
}
[ "$PRINT_LATEST" -eq 1 ] || check_bin_dir

LOOK=0
ASKING=0
CASSETTE=0
RESIZED=0
REELS_PID=""
TTY_STATE=""
ROWS_BELOW=3
LABEL="$SLUG"

start_look() {
  LOOK=1
  esc="$(printf '\033')"
  RESET="${esc}[0m"
  BOLD="${esc}[1m"
  GREEN="${esc}[32m"
  BLUE="${esc}[94m"
  GREY="${esc}[2m"
  case "${TERM}:${COLORTERM:-}" in
    *256color*|*:?*) BLUE="${esc}[38;5;27m"; GREY="${esc}[38;5;244m" ;;
  esac
  case "${TERM}:${LC_ALL:-${LC_CTYPE:-${LANG:-}}}" in
    linux:*) UTF8=0 ;;
    *[Uu][Tt][Ff]8*|*[Uu][Tt][Ff]-8*) UTF8=1 ;;
    *) UTF8=0 ;;
  esac
  if [ "$UTF8" -eq 1 ]; then
    OK='✓' TAPE='━' EMPTY='╌' REEL_DONE='◉'
  else
    OK='ok' TAPE='=' EMPTY='-' REEL_DONE='(o)'
  fi
  size="$(stty size </dev/tty 2>/dev/null)" || size="0 0"
  TAGLINE="your AI coding sessions, kept and searchable"
  [ "${size#* }" -ge 72 ] || TAGLINE=""
  if [ "${size#* }" -ge 60 ] && [ "${size% *}" -ge 14 ]; then
    CASSETTE=1
  fi
  # why: an Enter that somebody types during the download would move the lines and answer the question
  TTY_STATE="$(stty -g </dev/tty 2>/dev/null)" || TTY_STATE=""
  [ -z "$TTY_STATE" ] || stty -echo </dev/tty
  trap 'RESIZED=1' WINCH
  printf '\033[?25l\n'
  [ "$CASSETTE" -eq 1 ] || return 0
  if [ "$UTF8" -eq 1 ]; then
    printf '  ╭───────────────╮\n\n  ╰──╲_________╱──╯   %s\n\n' "${GREY}${TAGLINE}${RESET}"
  else
    printf '  .-----------------.\n\n  %s   %s\n\n' "'---\\_________/---'" "${GREY}${TAGLINE}${RESET}"
  fi
  draw_reels 0 0
}

# why: one printf for each picture, so that ending the reels never leaves half of one behind
draw_reels() {
  [ "$CASSETTE" -eq 1 ] && [ "$RESIZED" -eq 0 ] || return 0
  if [ "$UTF8" -eq 1 ]; then
    wall='│' gap=' '
    case "$1" in 0) reel='◐' ;; 1) reel='◓' ;; 2) reel='◑' ;; 3) reel='◒' ;; *) reel="$REEL_DONE" ;; esac
  else
    wall='|' gap=''
    case "$1" in 0) reel='(|)' ;; 1) reel='(/)' ;; 2) reel='(-)' ;; 3) reel='(\)' ;; *) reel="$REEL_DONE" ;; esac
  fi
  full="" rest="" cell=0
  while [ "$cell" -lt 7 ]; do
    if [ "$cell" -lt "$2" ]; then full="${full}${TAPE}"; else rest="${rest}${EMPTY}"; fi
    cell=$((cell + 1))
  done
  printf '\r\033[%dA  %s\033[%dB\r' "$ROWS_BELOW" \
    "${wall}${gap} ${BLUE}${reel} ${full}${RESET}${GREY}${rest}${RESET} ${BLUE}${reel}${RESET}${gap} ${wall}   ${BOLD}${LABEL}${RESET}" "$ROWS_BELOW"
}

turn_reels() {
  RESIZED=0
  trap 'RESIZED=1' WINCH
  turn=0 filled=0 total=""
  while [ -e "${WORK_DIR}/turning" ] && [ "$RESIZED" -eq 0 ]; do
    # why: looking at the size once in a turn keeps the drawing under 1 % of a core
    if [ "$turn" -eq 0 ] && [ -z "$total" ] && [ -s "${WORK_DIR}/${ARCHIVE}" ]; then
      total="$(tr -d '\r' < "${WORK_DIR}/head" | awk 'tolower($1) == "content-length:" { n = $2 } END { if (n > 0) print n }')"
      total="${total:-0}"
    fi
    if [ "$turn" -eq 0 ] && [ "${total:-0}" -gt 0 ]; then
      filled=$(($(wc -c < "${WORK_DIR}/${ARCHIVE}") * 6 / total))
    fi
    draw_reels "$turn" "$filled"
    turn=$(((turn + 1) % 4))
    sleep 0.25 2>/dev/null || sleep 1
  done
}

start_reels() {
  [ "$LOOK" -eq 1 ] || return 0
  printf '\r\033[K  %s' "${GREY}$1${RESET}"
  [ "$CASSETTE" -eq 1 ] && [ "$RESIZED" -eq 0 ] || return 0
  : > "${WORK_DIR}/turning"
  turn_reels &
  REELS_PID=$!
}

stop_reels() {
  [ "$LOOK" -eq 1 ] || return 0
  # why: a signal that comes right after the start is lost in some shells, so the file ends the reels in any case
  rm -f "${WORK_DIR}/turning"
  if [ -n "$REELS_PID" ]; then
    kill "$REELS_PID" 2>/dev/null || true
    wait "$REELS_PID" 2>/dev/null || true
    REELS_PID=""
  fi
  printf '\r\033[K'
}

# why: one connection per step saves round trips on slow links; without a limit a stalled server would hang
fetch() {
  curl -fsSL --fail-early --proto '=https' --tlsv1.2 --connect-timeout 10 --speed-limit 1000 --speed-time 30 "$@"
}

check_not_html() {
  case "$(head -c 64 "$2" | LC_ALL=C tr -d '\000 \t\r\n')" in
    '<'*) ;;
    *) return 0 ;;
  esac
  end_look
  printf 'error: a web page came back instead of the release file %s; nothing was installed\n' "$1" >&2
  printf 'A Wi-Fi sign-in page, a proxy or a firewall may be in the way. Sign in with your browser and try again,\nor download it by hand: %s\n' "$BY_HAND" >&2
  exit 1
}

failed() {
  end_look
  [ ! -f "${WORK_DIR}/err" ] || cat "${WORK_DIR}/err" >&2
  [ -z "${2:-}" ] || printf 'error: %s could not be downloaded; nothing was installed\n' "$2" >&2
  case "$(cat "${WORK_DIR}/err" 2>/dev/null)" in
    *'error: 403'*|*'code 403'*|*'response 403'*)
      printf 'A proxy, VPN or firewall may be blocking the download. You can download it by hand: %s\n' "$BY_HAND" >&2 ;;
  esac
  exit "$1"
}

ticked() {
  [ "$LOOK" -eq 1 ] || return 0
  note "$1" "$2"
  ROWS_BELOW=$((ROWS_BELOW + 1))
}

note() {
  printf '  %s %-11s %s\n' "${GREEN}${OK}${RESET}" "$1" "${GREY}$2${RESET}"
}

end_look() {
  [ "$LOOK" -eq 1 ] || return 0
  stop_reels
  LOOK=0
  printf '\033[?25h'
  [ -z "$TTY_STATE" ] || stty "$TTY_STATE" </dev/tty
}

# why: with `curl ... | sh` the input is this script, so the answer comes from the terminal
ask() {
  if [ -n "$TTY_STATE" ]; then
    stty -icanon -echo min 0 time 0 </dev/tty
    dd bs=4096 count=1 </dev/tty >/dev/null 2>&1 || true
    stty "$TTY_STATE" </dev/tty
  fi
  ASKING=1
  printf '  %s [Y/n] ' "$1"
  IFS= read -r answer </dev/tty || { printf '\n'; answer=n; }
  ASKING=0
  case "$answer" in
    ''|[Yy]|[Yy][Ee][Ss]) return 0 ;;
    *) return 1 ;;
  esac
}

in_home() {
  case "$1" in
    "$HOME"/*) printf '~/%s' "${1#"$HOME"/}" ;;
    *) printf '%s' "$1" ;;
  esac
}

ARCHIVE="${SLUG}-${TARGET}.tar.gz"
OLD_VERSION=""
if [ -f "$RECEIPT" ]; then
  OLD_VERSION="$(sed -n "1s/^# ${SLUG}-receipt v1 //p" "$RECEIPT")"
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/${SLUG}.XXXXXX")"
cleanup() {
  trap '' INT TERM
  end_look
  rm -rf "$WORK_DIR"
  for bin in $UNIX_BINS; do
    rm -f "${BIN_DIR}/.${bin}.install.$$"
  done
  rm -f "${RECEIPT}.$$"
}
trap cleanup EXIT
trap '[ "$ASKING" -eq 0 ] || echo; exit 130' INT
trap 'exit 143' TERM

printf '%s\n' "$ALLOWED_SIGNERS_CONTENT" > "${WORK_DIR}/allowed_signers"
if person_is_here; then start_look; fi

verify_signature() {
  ssh-keygen -Y verify -f "${WORK_DIR}/allowed_signers" -I "$SIGNER_IDENTITY" -n "$SIGN_NAMESPACE" \
    -s "${WORK_DIR}/$1.sig" < "${WORK_DIR}/$1" >/dev/null && return 0
  printf 'error: the signature of %s/%s is wrong; nothing was installed\n' "$BASE_URL" "${2:-$1}" >&2
  exit 1
}

if [ "$VERSION" = "latest" ]; then
  start_reels "looking for the newest version"
  fetch -D "${WORK_DIR}/head" \
    "${BASE_URL}/releases.json" -o "${WORK_DIR}/releases.json" \
    "${BASE_URL}/releases.json.sig" -o "${WORK_DIR}/releases.json.sig" \
    2>"${WORK_DIR}/err" || failed $? "${BASE_URL}/releases.json"
  stop_reels
  check_not_html "${BASE_URL}/releases.json" "${WORK_DIR}/releases.json"
  check_not_html "${BASE_URL}/releases.json.sig" "${WORK_DIR}/releases.json.sig"
  verify_signature releases.json
  LATEST="$(sed -n 's/.*"latest"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "${WORK_DIR}/releases.json" | head -n 1)"
  if [ -z "$LATEST" ]; then
    printf 'error: signed releases.json did not specify latest version\n' >&2
    exit 1
  fi
  if [ "$PRINT_LATEST" -eq 1 ]; then
    printf '%s\n' "$LATEST"
    exit 0
  fi
  if [ -n "$UPDATE_TO" ] && [ "$UPDATE_TO" != "$LATEST" ]; then
    printf 'error: the newest version is now %s, not %s; run the update again\n' "$LATEST" "$UPDATE_TO" >&2
    exit 1
  fi
  VERSION="$LATEST"
fi
case "$VERSION" in
  v*) ;;
  *) VERSION="v${VERSION}" ;;
esac

# why: the same programs are ~40% smaller as xz, and signed releases.json says whether this release has them
if [ "$OS_RAW" = Darwin ] || command -v xz >/dev/null 2>&1; then
  if [ -f "${WORK_DIR}/releases.json" ] && grep -Fq "\"${VERSION}/${SLUG}-${TARGET}.tar.xz\"" "${WORK_DIR}/releases.json" 2>/dev/null; then
    ARCHIVE="${SLUG}-${TARGET}.tar.xz"
  fi
fi

REL_URL="${BASE_URL}/${VERSION}"

if [ "$LOOK" -eq 0 ]; then
  printf 'Downloading %s (%s) from %s...\n' "$ARCHIVE" "$VERSION" "$BASE_URL"
fi
LABEL="${SLUG} ${VERSION#v}"
start_reels "downloading"
fetch -D "${WORK_DIR}/head" \
  "${REL_URL}/SHA256SUMS" -o "${WORK_DIR}/SHA256SUMS" \
  "${REL_URL}/SHA256SUMS.sig" -o "${WORK_DIR}/SHA256SUMS.sig" \
  "${REL_URL}/${ARCHIVE}" -o "${WORK_DIR}/${ARCHIVE}" \
  2>"${WORK_DIR}/err" || failed $? "${REL_URL}/SHA256SUMS"
stop_reels
check_not_html "${REL_URL}/SHA256SUMS" "${WORK_DIR}/SHA256SUMS"
check_not_html "${REL_URL}/SHA256SUMS.sig" "${WORK_DIR}/SHA256SUMS.sig"
check_not_html "${REL_URL}/${ARCHIVE}" "${WORK_DIR}/${ARCHIVE}"
draw_reels 0 6
archive_bytes="$(wc -c < "${WORK_DIR}/${ARCHIVE}")"
ticked "downloaded" "$((archive_bytes / 1000000)) MB from ${BASE_URL#https://}"

verify_signature SHA256SUMS "${VERSION}/SHA256SUMS"
ticked "signature" "signed by ${SIGNER_IDENTITY}"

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
ticked "checksum" "matches the signed list"

# why: only the signed list says which files belong to a version, so an old release cannot pass for the new one
if [ -f "${WORK_DIR}/releases.json" ]; then
  LISTED_SHA="$(tr -d ' \t\r\n' < "${WORK_DIR}/releases.json" |
    sed -n "s|.*\"path\":\"${VERSION}/${ARCHIVE}\",\"sha256\":\"\([0-9a-f]*\)\".*|\1|p")"
  if [ "$LISTED_SHA" != "$ACTUAL_SHA" ]; then
    printf 'error: signed releases.json lists another %s for %s\n' "$ARCHIVE" "$VERSION" >&2
    exit 1
  fi
fi

mkdir -p "${WORK_DIR}/unpack" "$BIN_DIR"
remove_unfinished
# why: with -o root doesn't take over the owner in the archive, a user that a small container doesn't have
case "$ARCHIVE" in
  *.xz) tar -xJof "${WORK_DIR}/${ARCHIVE}" -C "${WORK_DIR}/unpack" ;;
  *) tar -xzof "${WORK_DIR}/${ARCHIVE}" -C "${WORK_DIR}/unpack" ;;
esac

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
    bin_sha="$(sha256_of "${WORK_DIR}/unpack/${bin}")"
    [ -n "$bin_sha" ] || { printf 'error: could not work out the checksum of %s; nothing was installed\n' "$bin" >&2; exit 1; }
    printf '%s  %s\n' "$bin_sha" "$bin" >> "${WORK_DIR}/new"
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

if [ "$LOOK" -eq 0 ]; then
  printf 'Verified OpenSSH signature + SHA-256 and installed %s %s into %s\n' "$SLUG" "$VERSION" "$BIN_DIR"
fi
[ -z "$UPDATE_TO" ] || exit 0

# why: $SHELL is only the login shell, and many people start fish or zsh from inside it
user_shell() {
  shell_name="$(ps -p "$PPID" -o comm= 2>/dev/null | sed 's/^-//; s,.*/,,; s/[[:space:]]*$//')" || shell_name=""
  case "$shell_name" in
    bash|zsh|fish) ;;
    *) shell_name="$(basename "${SHELL:-sh}")" ;;
  esac
  printf '%s' "$shell_name"
}


# why: bash on a Mac reads only the first of these files, so a new .bash_profile would switch an old .profile off
mac_bash_file() {
  for rc_name in .bash_profile .bash_login .profile; do
    if [ -f "${HOME}/${rc_name}" ]; then
      printf '%s' "${HOME}/${rc_name}"
      return 0
    fi
  done
  printf '%s' "${HOME}/.bash_profile"
}

find_path_file() {
  path_dir="$(cd "$BIN_DIR" && pwd)"
  path_shell="$(user_shell)"
  case "$path_shell" in
    fish) rc_file="" ;;
    zsh) rc_file="${ZDOTDIR:-$HOME}/.zshrc" ;;
    bash) if [ "$OS_RAW" = Darwin ]; then rc_file="$(mac_bash_file)"; else rc_file="${HOME}/.bashrc"; fi ;;
    *) rc_file="${HOME}/.profile" ;;
  esac
  path_line="export PATH=\"$(for_double_quotes "$path_dir"):\$PATH\""
}

path_file_writable_type() {
  [ ! -L "$rc_file" ] && { [ ! -e "$rc_file" ] || [ -f "$rc_file" ]; }
}

path_help() {
  find_path_file
  printf '\n%s is not on your PATH, so new terminals will not find %s.\n' "$path_dir" "$SLUG"
  if [ "$path_shell" = fish ]; then
    printf 'To fix that for good, run this once in fish:\n  fish_add_path %s\n' "$(as_word "$path_dir")"
    return 0
  fi
  if ! path_file_writable_type; then
    printf 'Leaving %s alone because it is linked or is not a regular file.\n' "$rc_file"
    printf 'For this window, run:\n  %s\n' "$path_line"
    window_told=1
    return 0
  fi
  printf 'To fix that for good, run this once:\n'
  printf '  echo %s >> "%s"\n' "$(in_single_quotes "$path_line")" "$(for_double_quotes "$rc_file")"
  printf 'For this window, also run:\n  %s\n' "$path_line"
  window_told=1
}

# why: a second line for the same folder helps nobody, also when the first one says $HOME or ~
path_is_in_file() {
  [ -f "$rc_file" ] || return 1
  if grep -Fq "$path_line" "$rc_file"; then return 0; fi
  WHOLE="$path_dir" TAIL="${path_dir#"$HOME"}" awk '
    function named(text, dir,   at, next_char) {
      while ((at = index(text, dir)) > 0) {
        next_char = substr(text, at + length(dir), 1)
        if (next_char == "" || index(":\"; )" "\047", next_char)) return 1
        text = substr(text, at + length(dir))
      }
      return 0
    }
    /^[[:space:]]*#/ || !/PATH/ { next }
    named($0, ENVIRON["WHOLE"]) { found = 1 }
    ENVIRON["TAIL"] != ENVIRON["WHOLE"] && (named($0, "$HOME" ENVIRON["TAIL"]) || named($0, "${HOME}" ENVIRON["TAIL"]) || named($0, "~" ENVIRON["TAIL"])) { found = 1 }
    END { exit !found }' "$rc_file"
}

add_to_path_file() {
  path_file_writable_type || return 1
  (
    if [ -s "$rc_file" ] && [ -n "$(tail -c 1 "$rc_file")" ]; then
      printf '\n' >> "$rc_file"
    fi
    printf '%s %s\n' "$path_line" "$PATH_MARK" >> "$rc_file"
  ) 2>/dev/null
}

path_is_known() {
  find_path_file
  path_is_in_file || return 1
  note "PATH" "$(in_home "$rc_file") has $(in_home "$path_dir") already, open a new terminal"
}

offer_path() {
  if path_is_known; then return 0; fi
  shown_dir="$(in_home "$path_dir")"
  if [ "$path_shell" = fish ]; then
    ask "${shown_dir} is not on your PATH. Add it for fish?" || return 0
    if fish -c "fish_add_path $(as_word "$path_dir")" </dev/null >/dev/null 2>&1; then
      note "added" "new terminals find ${SLUG}"
    else
      path_help
    fi
    return 0
  fi
  if ! path_file_writable_type; then
    path_help
    return 0
  fi
  shown_file="$(in_home "$rc_file")"
  ask "${shown_dir} is not on your PATH. Add it to ${shown_file}?" || return 0
  if add_to_path_file; then
    note "added" "new terminals find ${SLUG}"
  else
    printf '  %s could not be written.\n' "$shown_file"
    path_help
  fi
}

# why: `up` makes this computer's own archive the target, which would take somebody away from their team
team_server() {
  sed -n 's/^server_url = "\(.*\)"$/\1/p' "${CFG_ROOT}/${SLUG}/config.toml" 2>/dev/null | grep -v '^http://127\.0\.0\.1:'
}

restart_help() {
  units=""
  labels=""
  for part in "${SLUG}-watch.service:${SLUG}" "${SLUG}d.service:${SLUG}d"; do
    if owned_service "${CFG_ROOT}/systemd/user/${part%:*}" "${part#*:}" "Description=Tapekeep "; then
      units="${units} ${part%:*}"
    fi
  done
  for part in "org.agentoss.${SLUG}.daemon:${SLUG}d" "org.agentoss.${SLUG}.watch:${SLUG}"; do
    if owned_service "${HOME}/Library/LaunchAgents/${part%:*}.plist" "${part#*:}" "<string>${part%:*}</string>"; then
      labels="${labels} ${part%:*}"
    fi
  done
  printf '  A Tapekeep that is running stays on the old version until you restart it:\n'
  if [ -n "$units" ]; then
    printf '    systemctl --user restart%s\n' "$units"
  elif [ -n "$labels" ]; then
    for part in $labels; do
      printf '    launchctl kickstart -k gui/%s/%s\n' "$(id -u)" "$part"
    done
  else
    printf '    run `%s down`, end a window with `watch` in it with Ctrl+C, then start it as before\n' "$CLI_PREFIX"
  fi
}

next_step() {
  printf '\n  %s  %s\n\n' "$1" "${BOLD}${CLI_PREFIX} $2${RESET}"
}

# why: the installer cannot change the PATH of the window it runs in, so what it prints must work there as it stands
start_later() {
  printf '\n  Next step:  %s\n' "${BOLD}${CLI_PREFIX} up${RESET}"
  printf '  Or a demo:  %s\n' "${BOLD}${CLI_PREFIX} demo${RESET}"
  printf '  Your card:  %s\n\n' "${BOLD}${CLI_PREFIX} hello${RESET}"
  if [ "$has_path" -eq 1 ] || [ "$window_told" -eq 1 ] || [ "$path_shell" = fish ]; then return 0; fi
  printf '  To type just %s in this window, run this first:\n    %s\n\n' "$SLUG" "$path_line"
}

talk_to_the_person() {
  "${BIN_DIR}/${SLUG}" --version >/dev/null 2>"${WORK_DIR}/err" || failed $?
  draw_reels done 7
  shown_bin="$(in_home "$BIN_DIR")"
  if [ -z "$OLD_VERSION" ]; then
    ticked "installed" "${SLUG} and ${SLUG}d in ${shown_bin}"
  elif [ "$OLD_VERSION" = "$VERSION" ]; then
    ticked "installed" "${VERSION#v} again in ${shown_bin}"
  else
    ticked "updated" "from ${OLD_VERSION#v} to ${VERSION#v} in ${shown_bin}"
  fi
  end_look
  printf '\n'

  CLI_PREFIX="$SLUG"
  has_path=1
  window_told=0
  case ":${PATH}:" in
    *":${BIN_DIR}:"*) ;;
    *)
      has_path=0
      CLI_PREFIX="$(as_word "${BIN_DIR}/${SLUG}")"
      case "${SUDO_USER:-}:${BIN_DIR}" in
        :"$HOME"/*) CLI_PREFIX="~/$(as_word "${BIN_DIR#"$HOME"/}/${SLUG}")" ;;
      esac
      ;;
  esac
  if [ -n "$OLD_VERSION" ]; then
    restart_help
    [ "$has_path" -eq 1 ] || with_sudo || path_is_known || path_help
    printf '\n'
    return 0
  fi
  # why: with sudo the first start would read root's folders and leave files that only root can change, and ~ is root's too
  if with_sudo; then
    next_step "Next step, without sudo:" "up"
    return 0
  fi
  joined="$(team_server)" || joined=""
  if [ -n "$joined" ]; then
    if [ "$has_path" -eq 0 ]; then
      offer_path
      printf '\n'
    fi
    printf '  This computer is set up for %s already.\n' "$joined"
    next_step "To see how it is doing:" "status"
    return 0
  fi
  if [ -n "$TTY_STATE" ]; then
    stty -icanon -echo min 0 time 0 </dev/tty
    dd bs=4096 count=1 </dev/tty >/dev/null 2>&1 || true
    stty "$TTY_STATE" </dev/tty
  fi
  card=0
  "${BIN_DIR}/${SLUG}" hello --installed-at "$STARTED" </dev/tty || card=$?
  [ -z "$TTY_STATE" ] || stty "$TTY_STATE" </dev/tty
  if [ "$has_path" -eq 0 ]; then
    offer_path
    printf '\n'
  fi
  if [ "$card" -eq 10 ]; then
    cleanup
    trap - EXIT INT TERM
    exec "${BIN_DIR}/${SLUG}" up </dev/tty
  fi
  if [ "$card" -eq 11 ]; then
    if ! ask "Start Tapekeep now?"; then
      start_later
      return 0
    fi
    cleanup
    trap - EXIT INT TERM
    exec "${BIN_DIR}/${SLUG}" up </dev/tty
  fi
  start_later
  return 0
}

if [ "$LOOK" -eq 1 ]; then
  talk_to_the_person
  exit 0
fi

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
  printf '  %s up                 # start local vault + background watcher\n' "$CLI_PREFIX"
  printf '  %s demo               # try an ephemeral seeded team demo\n' "$CLI_PREFIX"
fi
