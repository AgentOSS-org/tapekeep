#!/usr/bin/env bash

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
# shellcheck source=tests/say-why.sh
source "$REPO_ROOT/tests/say-why.sh"
GATE_FILES="$TMP"
STUB="$TMP/stub"
SERVED="$TMP/served"
CALLS="$TMP/calls"
mkdir -p "$STUB" "$SERVED/v0.1.0" "$SERVED/v0.2.0"

fail() {
  echo "FAIL: $*" >&2
  [[ -f "$TMP/out" ]] && tail -c 4000 "$TMP/out" | sed 's/^/  | /' >&2
  exit 1
}

# why: stubs keep the test off the network and away from the real user service manager
for tool in systemctl launchctl; do
  printf '#!/bin/sh\necho "%s $*" >> "%s"\n' "$tool" "$CALLS" > "$STUB/$tool"
done
cat > "$STUB/curl" <<EOF
#!/bin/sh
url=
while [ "\$#" -gt 0 ]; do
  case "\$1" in
    -D|--proto|--connect-timeout|--speed-limit|--speed-time) shift 2 ;;
    -o)
      out="\$2"
      case "\$url" in *.tar.gz|*.tar.xz) sleep "\${SLOW:-0}" ;; esac
      cp "$SERVED/\${url#https://get.tapekeep.dev/}" "\$out"
      url=
      shift 2
      ;;
    https://*) url="\$1"; shift ;;
    *) shift ;;
  esac
done
EOF
chmod +x "$STUB"/*

ssh-keygen -q -t ed25519 -N '' -C test -f "$TMP/key"
INSTALLER="$TMP/install.sh"
PS_INSTALLER="$TMP/install.ps1"
python3 - "$REPO_ROOT/install" "$TMP" <<'PY'
import pathlib, re, sys
src, tmp = map(pathlib.Path, sys.argv[1:])
key = " ".join((tmp / "key.pub").read_text().split()[:2])
signer = "'release@agentoss.org namespaces=\"agentoss-release\" " + key + "'"
for name, var in (("install.sh", "ALLOWED_SIGNERS_CONTENT="), ("install.ps1", "$AllowedSigners = ")):
    value = "(?:@'\n[^']*\n'@|'[^']*')$"
    text, n = re.subn("^" + re.escape(var) + value, lambda _: var + signer, (src / name).read_text(), flags=re.M)
    assert n == 1, name
    (tmp / name).write_text(text)
PY

case "$(uname -s):$(uname -m)" in
  Linux:x86_64) TARGET=x86_64-unknown-linux-gnu ;;
  Linux:aarch64) TARGET=aarch64-unknown-linux-gnu ;;
  Darwin:arm64) TARGET=aarch64-apple-darwin ;;
  *) TARGET=x86_64-apple-darwin ;;
esac
digest() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | awk '{print $1}'; }
for ver in v0.1.0 v0.2.0; do
  mkdir -p "$TMP/pkg-$ver"
  for bin in tapekeep tapekeepd; do
    printf '#!/bin/sh\nif [ "${1:-}" = hello ]; then exit "${HELLO_EXIT:-11}"; fi\necho "%s %s $*" >> "%s"\n[ ! -t 0 ] || echo "from a keyboard" >> "%s"\n' "$bin" "$ver" "$CALLS" "$CALLS" > "$TMP/pkg-$ver/$bin"
    printf '[ ! -e "$HOME/stubborn" ] || { echo "error: could not stop the server of x" >&2; exit 2; }\n' >> "$TMP/pkg-$ver/$bin"
    chmod +x "$TMP/pkg-$ver/$bin"
  done
  tar -C "$TMP/pkg-$ver" -czf "$SERVED/$ver/tapekeep-$TARGET.tar.gz" .
  printf '%s  tapekeep-%s.tar.gz\n' "$(digest "$SERVED/$ver/tapekeep-$TARGET.tar.gz")" "$TARGET" > "$SERVED/$ver/SHA256SUMS"
  echo "exe $ver" > "$TMP/tapekeep.exe"
  echo "exe d $ver" > "$TMP/tapekeepd.exe"
  python3 -m zipfile -c "$SERVED/$ver/tapekeep-x86_64-pc-windows-msvc.zip" "$TMP/tapekeep.exe" "$TMP/tapekeepd.exe"
  printf '%s  tapekeep-x86_64-pc-windows-msvc.zip\n' "$(digest "$SERVED/$ver/tapekeep-x86_64-pc-windows-msvc.zip")" >> "$SERVED/$ver/SHA256SUMS"
  ssh-keygen -q -Y sign -f "$TMP/key" -n agentoss-release "$SERVED/$ver/SHA256SUMS" 2>/dev/null
done

new_home() {
  H="$TMP/home-$1"
  BIN="$H/.local/bin"
  CFG="$H/.config/tapekeep"
  STATE="$H/.local/state/tapekeep"
  UNITS="$H/.config/systemd/user"
  mkdir -p "$BIN" "$UNITS"
  : > "$CALLS"
}
run() {
  local want="$1" rc=0
  shift
  env -i HOME="$H" PATH="$STUB:/usr/bin:/bin" sh "$INSTALLER" "$@" > "$TMP/out" 2>&1 || rc=$?
  [[ "$rc" == "$want" ]] || fail "install.sh $* exited $rc, expected $want"
}
seed_data() {
  mkdir -p "$CFG" "$STATE/spool"
  printf 'client_id = "cli_01TEST"\nhost_label = "h"\n' > "$CFG/config.toml"
  touch "$CFG/redact.toml" "$CFG/traceignore" "$CFG/config.toml.new-01TEST"
  printf 'a%.0s' {1..64} > "$STATE/redact-placeholder.key"
  touch "$STATE"/{allowlist-stops.json,amp-chats.json,chats-without-folder.json,client.db,client.db-wal,closed-folders.json,collector.lock,import.lock,last-poll-errors.json,last-update,last-update-check,local-archive.db,local-archive.db-shm,local-archive.db.pre-v2.bak,local-archive.db.server,local-archive.db.server.lock,mcp-configs.json,older-chats.json,tapekeepd.log,tapekeepd.pid,traceignore-left-out.json,up.lock,update.lock} "$STATE/spool/a.zst"
}
seed_unit() {
  printf '[Unit]\nDescription=Tapekeep Local Loopback Archive Server\n[Service]\nExecStart=%s --db x serve\n' "$1" > "$UNITS/tapekeepd.service"
}

new_home foreign
printf '#!/bin/sh\necho "foreign ran" >> "%s"\n' "$CALLS" > "$BIN/tapekeep"
chmod +x "$BIN/tapekeep"
echo other > "$BIN/tapekeepd"
seed_unit /opt/other/tapekeepd
mkdir -p "$CFG" "$STATE"
echo notes > "$CFG/notes.txt"
echo notes > "$STATE/notes.txt"
before="$(cd "$H" && find . -type f -exec cksum {} + | sort)"
run 1 --uninstall
run 1 --uninstall --purge-data
run 1 --version v0.1.0 --no-run-demo
grep -q 'was not installed by install.sh' "$TMP/out" || fail "install did not explain the refusal"
[[ "$before" == "$(cd "$H" && find . -type f -exec cksum {} + | sort)" ]] || fail "files Tapekeep never installed were changed"
[[ ! -s "$CALLS" ]] || fail "uninstall ran a foreign binary or touched a foreign service: $(cat "$CALLS")"

new_home empty
run 0 --uninstall --purge-data

new_home owned
run 0 --version v0.1.0 --no-run-demo
run 0 --version v0.2.0 --no-run-demo
grep -q v0.2.0 "$BIN/tapekeep" || fail "upgrade did not replace the binary"
seed_unit "$BIN/tapekeepd"
seed_data
run 0 --uninstall
[[ -z "$(ls -A "$BIN")" ]] || fail "uninstall left files in the bin dir: $(ls -A "$BIN")"
[[ ! -e "$UNITS/tapekeepd.service" ]] || fail "uninstall left its own service file"
grep -q 'tapekeep v0.2.0 down' "$CALLS" || fail "uninstall did not stop the daemon"
grep -q 'disable --now tapekeepd.service' "$CALLS" || fail "uninstall did not disable its service"
[[ -f "$CFG/config.toml" && -f "$STATE/local-archive.db" ]] || fail "plain uninstall removed user data"
run 0 --uninstall --purge-data
[[ ! -e "$CFG" && ! -e "$STATE" ]] || fail "purge left Tapekeep data behind"

new_home stubborn
run 0 --version v0.1.0 --no-run-demo
seed_unit "$BIN/tapekeepd"
seed_data
touch "$H/stubborn"
run 1 --uninstall --purge-data
grep -q 'could not stop the server of x' "$TMP/out" || fail "uninstall did not say that the server goes on running"
[[ -e "$BIN/tapekeep" && -e "$UNITS/tapekeepd.service" && -e "$STATE/local-archive.db" ]] || fail "uninstall removed files of a server that goes on running"
rm "$H/stubborn"
run 0 --uninstall --purge-data
[[ ! -e "$BIN/tapekeep" && ! -e "$STATE" ]] || fail "uninstall did not work after the server was gone"

for name in 'with a space' '100% R&D $x'; do
  new_home "$name"
  run 0 --version v0.1.0
  : > "$CALLS"
  env -i HOME="$H" PATH=/usr/bin:/bin sh -c "$(grep -F ' up  ' "$TMP/out")" || fail "the next step does not work in a folder like $name"
  grep -q 'tapekeep v0.1.0 up' "$CALLS" || fail "the next step did not start tapekeep in a folder like $name"
  seed_unit "\"${BIN//%/%%}/tapekeepd\""
  run 0 --uninstall
  [[ ! -e "$UNITS/tapekeepd.service" ]] || fail "uninstall left its own service file in a folder like $name"
done

new_home mixed
run 0 --version v0.1.0 --no-run-demo
echo changed >> "$BIN/tapekeepd"
seed_data
echo keep > "$STATE/spool/mine.txt"
echo keep > "$CFG/mine.txt"
run 1 --uninstall --purge-data
[[ ! -e "$BIN/tapekeep" && -e "$BIN/tapekeepd" ]] || fail "uninstall must remove the untouched binary and keep the changed one"
[[ -f "$STATE/spool/mine.txt" && -f "$CFG/mine.txt" ]] || fail "purge removed files Tapekeep did not create"
[[ ! -e "$STATE/local-archive.db" && ! -e "$STATE/redact-placeholder.key" ]] || fail "purge left Tapekeep data behind"

new_home links
mkdir -p "$H/elsewhere" "$H/.config" "$H/.local/state"
ln -s "$H/elsewhere" "$CFG"
printf 'client_id = "cli_01TEST"\n' > "$H/elsewhere/config.toml"
ln -s /bin/true "$BIN/tapekeep"
run 1 --uninstall --purge-data
[[ -L "$CFG" && -f "$H/elsewhere/config.toml" && -L "$BIN/tapekeep" ]] || fail "uninstall followed or removed a symlink"

new_home interrupted
run 0 --version v0.1.0 --no-run-demo
printf '%s  tapekeep\n%s  tapekeepd\n' "$(digest "$TMP/pkg-v0.2.0/tapekeep")" "$(digest "$TMP/pkg-v0.2.0/tapekeepd")" >> "$BIN/.tapekeep-receipt"
cp "$TMP/pkg-v0.2.0/tapekeep" "$BIN/tapekeep"
touch "$BIN/.tapekeep-receipt.1"
run 0 --version v0.2.0 --no-run-demo
[[ ! -e "$BIN/.tapekeep-receipt.1" ]] || fail "the next install left a file of the interrupted one behind"
run 0 --uninstall
[[ -z "$(ls -A "$BIN")" ]] || fail "recovery from an interrupted upgrade left files behind"
new_home no-checksum
run 0 --version v0.1.0 --no-run-demo
cp "$BIN/.tapekeep-receipt" "$TMP/receipt"
printf '#!/bin/sh\ncase "$*" in */unpack/*) exit 1 ;; esac\nexec /usr/bin/sha256sum "$@"\n' > "$STUB/sha256sum"
chmod +x "$STUB/sha256sum"
run 1 --version v0.2.0 --no-run-demo
rm "$STUB/sha256sum"
cmp -s "$BIN/.tapekeep-receipt" "$TMP/receipt" && cmp -s "$BIN/tapekeep" "$TMP/pkg-v0.1.0/tapekeep" || fail "a failed checksum changed the installed files"
path_case() {
  local shell="$1" rc_file="$2"
  new_home "path-$shell O'Brien & \$x 100%"
  env -i HOME="$H" SHELL="/bin/$shell" PATH="$STUB:/usr/bin:/bin" python3 -c 'import subprocess, sys; sys.exit(subprocess.call(sys.argv[1:]))' \
    sh "$INSTALLER" --version v0.1.0 --no-run-demo > "$TMP/out" 2>&1 || fail "install under $shell failed"
  [[ -z "$(find "$H" -maxdepth 1 -type f)" ]] || fail "the installer changed a shell file for $shell"
  if [[ "$shell" == fish ]]; then
    [[ "$(sh -c "fish_add_path() { printf %s \"\$1\"; }; $(grep -F '  fish_add_path ' "$TMP/out")")" == "$BIN" ]] || fail "no lasting PATH line for fish"
    return 0
  fi
  HOME="$H" sh -c "$(grep -F '  echo ' "$TMP/out")"
  [[ -f "$H/$rc_file" ]] || fail "the PATH line for $shell does not write $rc_file"
  [[ "$(env -i HOME="$H" PATH=/usr/bin:/bin sh -c ". \"\$HOME/$rc_file\"; command -v tapekeep")" == "$BIN/tapekeep" ]] || fail "the PATH line for $shell does not work"
  [[ "$(env -i HOME="$H" PATH=/usr/bin:/bin sh -c "$(grep '^  export PATH=' "$TMP/out"); command -v tapekeep")" == "$BIN/tapekeep" ]] || fail "the PATH line for this window does not work under $shell"
}
case "$(uname -s)" in Darwin) bash_rc=.bash_profile ;; *) bash_rc=.bashrc ;; esac
path_case bash "$bash_rc"
path_case zsh .zshrc
path_case fish -
path_case dash .profile

if [[ "$(uname -s)" == Linux ]]; then
  FEW="$TMP/few"
  mkdir -p "$FEW" "$TMP/musl"
  for tool in sh awk sed id uname getconf; do ln -s "$(command -v "$tool")" "$FEW/$tool"; done
  sed "s,/etc/os-release,$TMP/os-release,; s,/lib/ld-musl-,$TMP/musl/ld-musl-," "$INSTALLER" > "$TMP/elsewhere.sh"
  refused() {
    : > "$TMP/out"
    if env -i HOME="$H" PATH="$1" sh "$TMP/elsewhere.sh" --version v0.1.0 > "$TMP/out" 2>&1; then fail "it installed on a system where it can't"; fi
    [[ -z "$(ls -A "$BIN")" ]] || fail "it left files on a system where it can't run"
  }
  new_home missing
  while IFS='|' read -r ids command; do
    printf "$ids" > "$TMP/os-release"
    refused "$FEW"
    grep -q '^error: required command not found: curl tar ssh-keygen install$' "$TMP/out" || fail "it does not name all missing programs at once"
    grep -qE "^  (sudo )?$command\$" "$TMP/out" || fail "it does not say how to get them, expected $command"
  done <<'EOF'
ID=ubuntu\nID_LIKE=debian\n|apt install curl tar openssh-client coreutils
ID=arch\n|pacman -S curl tar openssh coreutils
ID="opensuse-tumbleweed"\nID_LIKE="opensuse suse"\n|zypper install curl tar openssh-clients coreutils
ID="rocky"\nID_LIKE="rhel centos fedora"\n|dnf install curl tar openssh-clients coreutils
EOF
  printf 'ID=void\n' > "$TMP/os-release"
  refused "$FEW"
  if grep -q 'To get what is missing' "$TMP/out"; then fail "it guesses the packages of a system it does not know"; fi

  new_home musl
  touch "$TMP/musl/ld-musl-x86_64.so.1"
  env -i HOME="$H" PATH="$FEW:$STUB:/usr/bin:/bin" sh "$TMP/elsewhere.sh" --version v0.1.0 --no-run-demo > "$TMP/out" 2>&1 || fail "a glibc system that also has musl was refused"
  ln -sf /bin/false "$FEW/getconf"
  new_home musl-only
  refused "$FEW"
  grep -q 'needs a Linux with glibc' "$TMP/out" || fail "it does not say that musl is the reason"
fi

new_home blocked
mkdir -p "$TMP/blocked"
blocked() {
  printf '#!/bin/sh\n%s\n' "$1" > "$TMP/blocked/curl"
  chmod +x "$TMP/blocked/curl"
  if env -i HOME="$H" PATH="$TMP/blocked:$STUB:/usr/bin:/bin" sh "$INSTALLER" "${@:2}" --no-run-demo > "$TMP/out" 2>&1; then fail "a blocked download was taken for an install"; fi
  [[ -z "$(ls -A "$BIN")" ]] || fail "a blocked download left files behind"
}
BY_HAND=https://github.com/AgentOSS-org/tapekeep/releases
while IFS='|' read -r code message; do
  blocked "echo 'curl: ($code) $message' >&2; exit $code" --version v0.1.0
  grep -qF "curl: ($code) $message" "$TMP/out" || fail "it hides what curl said"
  grep -q '^error: https://get.tapekeep.dev/v0.1.0/SHA256SUMS could not be downloaded; nothing was installed$' "$TMP/out" || fail "it does not name the address that is blocked"
  if [[ "$message" == *403* ]]; then
    grep -q "proxy, VPN or firewall may be blocking.*$BY_HAND" "$TMP/out" || fail "it does not say what may block the download: $message"
  elif grep -q 'firewall' "$TMP/out"; then
    fail "it blames a firewall for: $message"
  fi
done <<'EOF'
22|The requested URL returned error: 403
56|CONNECT tunnel failed, response 403
56|Received HTTP code 403 from proxy after CONNECT
22|The requested URL returned error: 404
6|Could not resolve host: get.tapekeep.dev
EOF

page_for() {
  printf '%s\n' \
    'url=' \
    'while [ $# -gt 0 ]; do' \
    '  case "$1" in' \
    '    -D|--proto|--connect-timeout|--speed-limit|--speed-time) shift 2 ;;' \
    '    -o)' \
    '      out="$2"' \
    "      case \"\$url\" in $1) printf '\\n <!DOCTYPE html><title>Sign in</title>' > \"\$out\" ;; *) cp \"$SERVED/\${url#https://get.tapekeep.dev/}\" \"\$out\" ;; esac" \
    '      url=; shift 2 ;;' \
    '    https://*) url="$1"; shift ;;' \
    '    *) shift ;;' \
    '  esac' \
    'done'
}
for file in SHA256SUMS SHA256SUMS.sig "tapekeep-$TARGET.tar.gz" releases.json; do
  if [[ "$file" == releases.json ]]; then where="$file" version=(); else where="v0.1.0/$file" version=(--version v0.1.0); fi
  blocked "$(page_for "*/$file")" "${version[@]}"
  grep -qF "error: a web page came back instead of the release file https://get.tapekeep.dev/$where; nothing was installed" "$TMP/out" || fail "it does not say that a web page came back for $file"
  grep -qF "$BY_HAND" "$TMP/out" || fail "it does not say where to get $file by hand"
  if grep -q 'signature' "$TMP/out"; then fail "it calls a web page a wrong signature"; fi
done

new_home path-set
env -i HOME="$H" PATH="$BIN:$STUB:/usr/bin:/bin" sh "$INSTALLER" --version v0.1.0 --no-run-demo > "$TMP/out" 2>&1 || fail "install with a working PATH failed"
grep -q 'PATH' "$TMP/out" && fail "the installer gave PATH advice that is not needed"

# why: the check of a release starts the installer from a person's terminal in just this way, and must never wait for an answer there
in_terminal() {
  local want="$1" rc=0 typed=()
  shift
  while [[ "$1" != -- ]]; do typed+=("$1"); shift; done
  shift
  env -i HOME="$H" SHELL=/bin/bash TERM=xterm-256color LANG=C.UTF-8 PATH="$STUB:/usr/bin:/bin" "${SETTINGS[@]}" \
    python3 "$REPO_ROOT/tests/in-a-terminal.py" "${typed[@]}" -- "$@" > "$TMP/out" 2>&1 || rc=$?
  [[ "$rc" == "$want" ]] || fail "in a terminal: $* exited $rc, expected $want"
  if grep -qE 'TIMED OUT|ECHO IS STILL OFF' "$TMP/out"; then fail "in a terminal: $* hung or left the terminal changed"; fi
}
is_plain() {
  if grep -q $'\033' "$TMP/out"; then fail "$1: colours or drawings"; fi
  if grep -qF '[Y/n]' "$TMP/out"; then fail "$1: a question"; fi
  cmp -s "$TMP/out" "$TMP/plain" || fail "$1: not the plain text of a run without a terminal: $(diff "$TMP/plain" "$TMP/out")"
}
person() { in_terminal "$1" "${@:2}" -- sh -c "cat '$INSTALLER' | sh -s -- --version $VER"; }
SETTINGS=()
VER=v0.1.0
RC="$H/.bashrc"

new_home machine
run 0 --version v0.1.0 --no-run-demo --bin-dir "$H/bin"
cp "$TMP/out" "$TMP/plain"
rm -r "$H/bin"
in_terminal 0 -- sh "$INSTALLER" --version v0.1.0 --no-run-demo --bin-dir "$H/bin"
is_plain "--no-run-demo in a terminal"

for setting in CI=true NO_COLOR=1 TERM=dumb; do
  new_home quiet
  rm -f "$BIN"/.tapekeep-receipt "$BIN"/*
  run 0 --version v0.1.0
  cp "$TMP/out" "$TMP/plain"
  rm -f "$BIN"/.tapekeep-receipt "$BIN"/*
  SETTINGS=("$setting")
  person 0
  is_plain "$setting"
done
SETTINGS=()

new_home person
RC="$H/.bashrc"
printf 'alias ll=ls' > "$RC"
person 0 --answers ,
[[ "$(grep -c '\.local/bin' "$RC")" == 1 && "$(head -n 1 "$RC")" == 'alias ll=ls' ]] || fail "the PATH line is missing, twice, or glued to the line before: $(cat "$RC")"
[[ "$(env -i HOME="$H" PATH=/usr/bin:/bin bash -c '. "$HOME/.bashrc"; command -v tapekeep')" == "$BIN/tapekeep" ]] || fail "the added PATH line does not work"
[[ "$(tail -n 2 "$CALLS")" == $'tapekeep v0.1.0 up\nfrom a keyboard' ]] || fail "Enter did not start tapekeep up at the keyboard: $(cat "$CALLS")"
grep -q 'installed.*tapekeep and tapekeepd in ~/.local/bin' "$TMP/out" || fail "the steps do not say where it is"
VER=v0.2.0
person 0
VER=v0.1.0
if grep -q 'will not find\|>>' "$TMP/out"; then fail "an update asks for a PATH line that is in .bashrc already"; fi
grep -q '~/.bashrc has ~/.local/bin already' "$TMP/out" || fail "an update does not say that a new terminal is enough"
{ echo 'export PATH="/data/other:$PATH" # added by the Tapekeep installer'; echo "# $(tail -n 1 "$RC")"; } | tee -a "$RC" >> "$H/others"
chmod 640 "$RC"
run 0 --uninstall
[[ "$(cat "$RC")" == "alias ll=ls"$'\n'"$(cat "$H/others")" ]] || fail "uninstall must take out its own PATH line and nothing else: $(cat "$RC")"
[[ ! -L "$RC" && "$(ls -l "$RC" | cut -c1-10)" == -rw-r----- && ! -e "$RC.before-tapekeep-uninstall" ]] || fail "uninstall changed the shell file permissions or left a backup"
person 0 --answers n,n
[[ "$(tr -cd '\033' < "$TMP/out" | wc -c)" -gt 10 ]] || fail "a person gets no colours"

printf '%s\n' 'PATH="$HOME/.local/bin:$PATH"' > "$RC"
before="$(cat "$RC")"
rm "$BIN/.tapekeep-receipt" "$BIN"/*
person 0 --answers n
[[ "$(cat "$RC")" == "$before" && "$(grep -cF '[Y/n]' "$TMP/out")" == 1 ]] || fail "it asked about a folder that is in .bashrc already"
grep -qF '~/.local/bin/tapekeep up' "$TMP/out" || fail "after a no there is no next step, or a long one"
: > "$CALLS"
env -i HOME="$H" PATH=/usr/bin:/bin sh -c "$(sed -n 's/\x1b\[[0-9;]*m//g; s/^  Next step: *//p' "$TMP/out")"
grep -q 'tapekeep v0.1.0 up$' "$CALLS" || fail "the next step does not work as it is printed"
: > "$CALLS"
env -i HOME="$H" PATH=/usr/bin:/bin sh -c "$(sed -n 's/\x1b\[[0-9;]*m//g; s/^  Or a demo: *//p' "$TMP/out")"
grep -q 'tapekeep v0.1.0 demo$' "$CALLS" || fail "the demo does not start as it is printed"
line="$(sed -n '/in this window, run this first:/{n;s/^ *//;s/\r$//;p;}' "$TMP/out")"
[[ "$(env -i HOME="$H" PATH=/usr/bin:/bin sh -c "$line; command -v tapekeep")" == "$BIN/tapekeep" ]] || fail "the line for this window does not work: $line"

new_home linked-shell
RC="$H/$bash_rc"
printf 'alias ll=ls' > "$H/dotfiles"
ln -s "$H/dotfiles" "$RC"
person 0 --answers ,n
[[ -L "$RC" && "$(cat "$H/dotfiles")" == 'alias ll=ls' ]] || fail "install wrote through a shell file link"
grep -qF '  export PATH=' "$TMP/out" || fail "no PATH instructions for a linked shell file"
if grep -qF '>>' "$TMP/out"; then fail "install suggested writing through a link"; fi
printf '\nexport PATH="%s:$PATH" # added by the Tapekeep installer\n' "$BIN" >> "$H/dotfiles"
chmod 640 "$H/dotfiles"
cp "$H/dotfiles" "$H/before"
run 1 --uninstall
grep -qF 'linked shell file' "$TMP/out" || fail "uninstall did not explain the linked PATH line"
cmp "$H/before" "$H/dotfiles" || fail "uninstall changed the link target"
[[ -L "$RC" && "$(ls -l "$H/dotfiles" | cut -c1-10)" == -rw-r----- && ! -e "$RC.before-tapekeep-uninstall" ]] || fail "uninstall changed the link or its target"

new_home dangling-shell
ln -s "$H/absent" "$H/$bash_rc"
person 0 --answers ,n
[[ -L "$H/$bash_rc" && ! -e "$H/absent" ]] || fail "install created the missing target of a shell file link"

new_home person-no
RC="$H/.bashrc"
person 0 --answers n,n
[[ ! -e "$RC" ]] || fail "it wrote into .bashrc after a no"
if grep -q ' up' "$CALLS"; then fail "it started Tapekeep after a no"; fi

new_home card-enter
SETTINGS=(HELLO_EXIT=10)
person 0 --answers n
[[ "$(tail -n 2 "$CALLS")" == $'tapekeep v0.1.0 up\nfrom a keyboard' ]] || fail "card exit 10 did not start tapekeep up: $(cat "$CALLS")"
if grep -qF 'Start Tapekeep now' "$TMP/out"; then fail "card exit 10 still asked Start Tapekeep now"; fi

new_home card-quit
SETTINGS=(HELLO_EXIT=0)
person 0 --answers n
if grep -q ' up' "$CALLS"; then fail "card exit 0 started tapekeep up"; fi
grep -qF 'Next step:' "$TMP/out" && grep -qF 'Your card:' "$TMP/out" || fail "card exit 0 did not print next steps"
SETTINGS=()

: > "$CALLS"
VER=v0.2.0
seed_unit "$BIN/tapekeepd"
person 0
if grep -qF '[Y/n]' "$TMP/out"; then fail "an update asked something"; fi
grep -q 'updated.*from 0.1.0 to 0.2.0' "$TMP/out" || fail "an update does not name both versions"
grep -q 'systemctl --user restart tapekeepd.service$' "$TMP/out" || fail "an update does not say how to restart the service"
VER=v0.1.0

new_home team
mkdir -p "$CFG"
echo 'server_url = "https://traces.example.com"' > "$CFG/config.toml"
person 0 --answers n
if grep -qF 'Start Tapekeep now' "$TMP/out"; then fail "it offered to start an own archive to somebody in a team"; fi

new_home with-sudo
mkdir -p "$TMP/as-root"
printf '#!/bin/sh\necho 0\n' > "$TMP/as-root/id"
chmod +x "$TMP/as-root/id"
SETTINGS=(SUDO_USER=me PATH="$TMP/as-root:$STUB:/usr/bin:/bin")
person 1
grep -q 'for root only' "$TMP/out" || fail "with sudo it does not say that root gets the programs"
[[ -z "$(ls -A "$BIN")" ]] || fail "with sudo it installed into root's home folder"
in_terminal 0 -- sh "$INSTALLER" --version v0.1.0 --bin-dir "$H/shared"
grep -q "without sudo: .*$H/shared/tapekeep up" "$TMP/out" || fail "with sudo and --bin-dir there is no next step"
if grep -qE 'bashrc|Y/n' "$TMP/out"; then fail "with sudo it asks, or names root's files"; fi
SETTINGS=()

if [[ "$(id -u)" != 0 ]]; then
  new_home locked
  chmod 555 "$H/.local"
  rmdir "$BIN" 2>/dev/null || chmod 555 "$BIN"
  run 1 --version v0.1.0
  chmod 755 "$H/.local" "$BIN" 2>/dev/null || true
  grep -q "^error: .*can't be written to" "$TMP/out" || fail "a folder that can't be written to is not named"
  if grep -qE 'Downloading|chown' "$TMP/out"; then fail "it downloads first, or blames another owner for a locked folder"; fi
  sed "s,ls -ldn,printf 'd 1 0 '; :," "$INSTALLER" > "$TMP/elsewhere.sh"
  chmod 555 "$BIN"
  env -i HOME="$H" PATH="$STUB:/usr/bin:/bin" sh "$TMP/elsewhere.sh" --version v0.1.0 > "$TMP/out" 2>&1 && fail "it installed into a locked folder"
  chmod 755 "$BIN"
  grep -qF '  sudo chown -R "$(id -u)" ~/.local/bin' "$TMP/out" || fail "it does not say how to get a folder back from root"
fi

new_home stopped-at-question
(trap '' INT; person 254 --stop-at 'Y/n')
[[ "$(tail -c 1 "$TMP/out" | od -An -c | tr -d ' ')" == '\n' ]] || fail "Ctrl+C at a question leaves the prompt on the same line"

SETTINGS=(SLOW=1)
new_home early
person 0 --early '\n\n' --answers n,n
if grep -q ' up' "$CALLS"; then fail "an Enter during the download answered the question"; fi

new_home stopped
mkdir "$H/tmp"
SETTINGS=(SLOW=3 TMPDIR="$H/tmp")
# why: Ctrl+C also ends the shell that started the installer, and Python counts that as -2
person 254 --stop-at downloading
[[ "$(tail -c 6 "$TMP/out")" == $'\033[?25h' ]] || fail "Ctrl+C left the cursor hidden"
[[ -z "$(ls -A "$H/tmp")" && -z "$(ls -A "$BIN")" ]] || fail "Ctrl+C left files behind"

new_home narrow
SETTINGS=(SLOW=1)
person 0 --size 30x50 --answers n,n
if grep -q '╭' "$TMP/out"; then fail "a narrow window got the cassette"; fi
new_home resized
person 0 --resize-at downloading --answers n,n
SETTINGS=(LC_ALL=C)
new_home ascii
person 0 --answers n,n
if LC_ALL=C grep -q '[^ -~[:space:]'$'\033'']' "$TMP/out"; then fail "a terminal without UTF-8 got other signs"; fi
echo "[installer-lifecycle] install.sh OK"

PWSH="${PWSH:-$(command -v pwsh || true)}"
if [[ -z "$PWSH" ]]; then
  echo "[installer-lifecycle] NOT CHECKED: install.ps1 (pwsh is not installed here)"
  exit 0
fi
cat > "$TMP/run.ps1" <<'PS1'
function Invoke-WebRequest([switch]$UseBasicParsing, [string]$Uri, [string]$OutFile) {
  if ($ProgressPreference -ne "SilentlyContinue") { throw "the slow progress bar is on" }
  Copy-Item -LiteralPath ($Uri -replace '^https://get\.tapekeep\.dev', $env:SERVED) -Destination $OutFile -ErrorAction Stop
}
$installer, $bin, $flags = $args
$flags = @($flags)
$named = @{ BinDir = $bin }
for ($i = 0; $i -lt $flags.Count; $i++) {
  $name = $flags[$i].TrimStart("-")
  if ($name -in "Version", "UpdateTo") { $i++; $named[$name] = $flags[$i] } else { $named[$name] = $true }
}
$global:LASTEXITCODE = 0
& $installer @named
exit $LASTEXITCODE
PS1
ps() {
  local want="$1" rc=0
  shift
  env -i HOME="$H" PATH=/usr/bin:/bin POWERSHELL_TELEMETRY_OPTOUT=1 SERVED="$SERVED" "$PWSH" -NoProfile -File "$TMP/run.ps1" "$PS_INSTALLER" "$BIN" "$@" > "$TMP/out" 2>&1 || rc=$?
  [[ "$rc" == "$want" ]] || fail "install.ps1 $* exited $rc, expected $want"
}

new_home ps-foreign
echo other > "$BIN/tapekeep.exe"
mkdir -p "$CFG" "$STATE"
echo notes > "$CFG/notes.txt"
echo notes > "$STATE/notes.txt"
ps 1 -Uninstall -PurgeData
[[ -f "$BIN/tapekeep.exe" && -f "$CFG/notes.txt" && -f "$STATE/notes.txt" ]] || fail "install.ps1 removed files Tapekeep never installed"
ps 1 -Version v0.1.0 -NoRunDemo
grep -q 'was not installed by install.ps1' "$TMP/out" || fail "install.ps1 did not refuse to overwrite a foreign binary"

new_home ps-altered
cp "$SERVED/v0.1.0/SHA256SUMS" "$TMP/original-sums"
printf '\n' >> "$SERVED/v0.1.0/SHA256SUMS"
ps 1 -Version v0.1.0 -NoRunDemo
grep -q 'OpenSSH signature verification failed' "$TMP/out" || fail "install.ps1 did not reject a changed checksum file"
[[ ! -e "$BIN/tapekeep.exe" ]] || fail "install.ps1 installed an unverified program"
cp "$TMP/original-sums" "$SERVED/v0.1.0/SHA256SUMS"

new_home ps-blocked
ps 1 -Version v0.3.0 -NoRunDemo
grep -q 'https://get.tapekeep.dev/v0.3.0/SHA256SUMS could not be' "$TMP/out" || fail "install.ps1 does not name the address it can't reach"
[[ -z "$(ls -A "$BIN")" ]] || fail "install.ps1 left files behind after a failed download"

new_home ps-owned
ps 0 -Version v0.1.0 -NoRunDemo
ps 0 -Version v0.2.0 -NoRunDemo
grep -q v0.2.0 "$BIN/tapekeep.exe" || fail "install.ps1 upgrade did not replace the binary"
seed_data
echo keep > "$STATE/mine.txt"
ps 1 -Uninstall -PurgeData
[[ ! -e "$BIN" ]] || fail "install.ps1 left its own files behind"
[[ ! -e "$CFG" && ! -e "$STATE/local-archive.db" && -f "$STATE/mine.txt" ]] || fail "install.ps1 purge removed the wrong files"

new_home ps-update
ZIP=tapekeep-x86_64-pc-windows-msvc.zip
list_release() {
  printf '{"latest":"v0.2.0","releases":[{"artifacts":[{"path":"v0.2.0/%s","sha256":"%s"}]}]}' "$ZIP" "$(digest "$SERVED/$1/$ZIP")" > "$SERVED/releases.json"
  rm -f "$SERVED/releases.json.sig"
  ssh-keygen -q -Y sign -f "$TMP/key" -n agentoss-release "$SERVED/releases.json" 2>/dev/null
}
ps 0 -Version v0.1.0 -NoRunDemo
list_release v0.1.0
ps 0 -PrintLatest
[[ "$(cat "$TMP/out")" == v0.2.0 ]] || fail "install.ps1 -PrintLatest did not name the latest version"
ps 1 -UpdateTo v0.2.0
grep -q 'lists another' "$TMP/out" && grep -q v0.1.0 "$BIN/tapekeep.exe" || fail "install.ps1 took a file that the signed list does not name"
ps 1 -NoRunDemo
grep -q 'lists another' "$TMP/out" && grep -q v0.1.0 "$BIN/tapekeep.exe" || fail "a plain install.ps1 took a file that the signed list does not name"
list_release v0.2.0
ps 1 -UpdateTo v0.3.0
ps 0 -UpdateTo v0.2.0
grep -q v0.2.0 "$BIN/tapekeep.exe" && grep -q v0.2.0 "$BIN/tapekeepd.exe" || fail "install.ps1 -UpdateTo did not replace both programs"
[[ "$(ls -A "$BIN" | LC_ALL=C sort | tr '\n' ' ')" == ".tapekeep-receipt tapekeep.exe tapekeepd.exe " ]] || fail "the update left files behind: $(ls -A "$BIN")"
touch "$BIN/.tapekeep.exe.old-1" "$BIN/.tapekeepd.exe.new" "$BIN/.tapekeep-receipt.new"
ps 0 -Uninstall
[[ ! -e "$BIN" ]] || fail "install.ps1 left files of an update behind"
echo "[installer-lifecycle] install.ps1 OK"
