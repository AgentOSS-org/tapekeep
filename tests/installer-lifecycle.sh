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
  [[ -f "$TMP/out" ]] && sed 's/^/  | /' "$TMP/out" >&2
  exit 1
}

# why: stubs keep the test off the network and away from the real user service manager
for tool in systemctl launchctl; do
  printf '#!/bin/sh\necho "%s $*" >> "%s"\n' "$tool" "$CALLS" > "$STUB/$tool"
done
cat > "$STUB/curl" <<EOF
#!/bin/sh
url= out=
while [ "\$#" -gt 0 ]; do
  case "\$1" in
    -o) out="\$2"; shift 2 ;;
    https://*) url="\$1"; shift ;;
    *) shift ;;
  esac
done
cp "$SERVED/\${url#https://get.tapekeep.dev/}" "\$out"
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
    printf '#!/bin/sh\necho "%s %s $*" >> "%s"\n' "$bin" "$ver" "$CALLS" > "$TMP/pkg-$ver/$bin"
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
  touch "$STATE"/{allowlist-stops.json,amp-chats.json,client.db,client.db-wal,closed-folders.json,collector.lock,import.lock,local-archive.db,local-archive.db-shm,local-archive.db.pre-v2.bak,local-archive.db.server,local-archive.db.server.lock,tapekeepd.log,tapekeepd.pid,traceignore-left-out.json,up.lock,last-poll-errors.json} "$STATE/spool/a.zst"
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

for name in 'with a space' '100% R&D $x'; do
  new_home "$name"
  run 0 --version v0.1.0
  : > "$CALLS"
  env -i HOME="$H" PATH=/usr/bin:/bin sh -c "$(grep -F ' up --background ' "$TMP/out")" || fail "the next step does not work in a folder like $name"
  grep -q 'tapekeep v0.1.0 up --background' "$CALLS" || fail "the next step did not start tapekeep in a folder like $name"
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
run 0 --version v0.2.0 --no-run-demo
run 0 --uninstall
[[ -z "$(ls -A "$BIN")" ]] || fail "recovery from an interrupted upgrade left files behind"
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

new_home path-set
env -i HOME="$H" PATH="$BIN:$STUB:/usr/bin:/bin" sh "$INSTALLER" --version v0.1.0 --no-run-demo > "$TMP/out" 2>&1 || fail "install with a working PATH failed"
grep -q 'PATH' "$TMP/out" && fail "the installer gave PATH advice that is not needed"
echo "[installer-lifecycle] install.sh OK"

PWSH="${PWSH:-$(command -v pwsh || true)}"
if [[ -z "$PWSH" ]]; then
  echo "[installer-lifecycle] NOT CHECKED: install.ps1 (pwsh is not installed here)"
  exit 0
fi
cat > "$TMP/run.ps1" <<'PS1'
function Invoke-WebRequest([switch]$UseBasicParsing, [string]$Uri, [string]$OutFile) {
  Copy-Item -LiteralPath ($Uri -replace '^https://get\.tapekeep\.dev', $env:SERVED) -Destination $OutFile -ErrorAction Stop
}
$installer, $bin, $flags = $args
$named = @{ BinDir = $bin }
for ($i = 0; $i -lt @($flags).Count; $i++) {
  if ($flags[$i] -eq "-Version") { $named.Version = $flags[++$i] } else { $named[$flags[$i].TrimStart("-")] = $true }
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

new_home ps-owned
ps 0 -Version v0.1.0 -NoRunDemo
ps 0 -Version v0.2.0 -NoRunDemo
grep -q v0.2.0 "$BIN/tapekeep.exe" || fail "install.ps1 upgrade did not replace the binary"
seed_data
echo keep > "$STATE/mine.txt"
ps 1 -Uninstall -PurgeData
[[ ! -e "$BIN" ]] || fail "install.ps1 left its own files behind"
[[ ! -e "$CFG" && ! -e "$STATE/local-archive.db" && -f "$STATE/mine.txt" ]] || fail "install.ps1 purge removed the wrong files"
echo "[installer-lifecycle] install.ps1 OK"
