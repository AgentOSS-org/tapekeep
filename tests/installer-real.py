#!/usr/bin/env python3

import functools
import hashlib
import http.server
import json
import os
import pathlib
import platform
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.request
import zipfile

REPO = pathlib.Path(__file__).resolve().parent.parent
WINDOWS = os.name == "nt"
MACOS = sys.platform == "darwin"
PORT = 7620
BASE = f"http://127.0.0.1:{PORT}"
TARGETS = {
    ("Darwin", "arm64"): "aarch64-apple-darwin",
    ("Darwin", "x86_64"): "x86_64-apple-darwin",
    ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
    ("Linux", "aarch64"): "aarch64-unknown-linux-gnu",
    ("Windows", "AMD64"): "x86_64-pc-windows-msvc",
}


def step(text):
    print(f"[installer-real] {text}", flush=True)


def fail(text):
    raise SystemExit(f"FAIL: {text}")


def check(ok, text):
    if not ok:
        fail(text)
    step(f"ok: {text}")


def session_line(n, text):
    return json.dumps({
        "type": "user", "uuid": f"u{n}", "sessionId": "s1", "timestamp": f"2026-12-18T12:00:0{n}Z",
        "message": {"role": "user", "content": text},
    }) + "\n"


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


class Machine:
    def __init__(self, tmp, archive):
        self.tmp = tmp
        self.home = tmp / "home"
        self.served = tmp / "served"
        self.log = self.home / ".claude" / "projects" / "demo" / "s1.jsonl"
        self.log.parent.mkdir(parents=True)
        self.log.write_text(session_line(1, "firstmarker please"), encoding="utf-8", newline="\n")
        self.serve(archive)
        self.env = dict(os.environ)
        for name in list(self.env):
            if name.startswith(("XDG_", "TAPEKEEP", "CLAUDE", "CODEX", "COPILOT")):
                del self.env[name]
        if WINDOWS:
            self.env.pop("HOME", None)
            local = self.home / "AppData" / "Local"
            local.mkdir(parents=True)
            self.env.update(USERPROFILE=str(self.home), LOCALAPPDATA=str(local),
                            APPDATA=str(self.home / "AppData" / "Roaming"))
            self.bin = local / "tapekeep" / "bin"
            self.names = ("tapekeep.exe", "tapekeepd.exe")
            self.online = self.env
        else:
            stub, no_systemd = tmp / "stub", tmp / "no-systemd"
            stub.mkdir()
            no_systemd.mkdir()
            self.write_stub(stub / "curl", CURL_STUB.replace("@SERVED@", str(self.served)))
            if not MACOS:
                self.write_stub(no_systemd / "systemctl", "#!/bin/sh\nexit 1\n")
            self.bin = self.home / ".local" / "bin"
            self.names = ("tapekeep", "tapekeepd")
            path = f"{self.bin}:{no_systemd}:/usr/bin:/bin:/usr/sbin:/sbin"
            self.env.update(HOME=str(self.home), SHELL="/bin/sh", GH_CONFIG_DIR=str(tmp / "gh"))
            # why: a released program asks only the real download server, so its own update needs the real curl
            self.online = self.env | {"PATH": path}
            self.env["PATH"] = f"{stub}:{path}"

    @staticmethod
    def write_stub(path, text):
        path.write_text(text)
        path.chmod(0o755)

    def offer(self, version, archive):
        release = self.served / version
        release.mkdir(parents=True)
        target = TARGETS[(platform.system(), platform.machine())]
        name = f"tapekeep-{target}" + (".zip" if WINDOWS else ".tar.gz")
        shutil.copy(archive, release / name)
        digest = hashlib.sha256((release / name).read_bytes()).hexdigest()
        (release / "SHA256SUMS").write_text(f"{digest}  {name}\n", newline="\n")
        listed = [{"version": version, "artifacts": [{"name": name, "path": f"{version}/{name}", "sha256": digest}]}]
        (self.served / "releases.json").write_text(json.dumps({"latest": version, "releases": listed}) + "\n", newline="\n")
        for path in (release / "SHA256SUMS", self.served / "releases.json"):
            path.with_name(path.name + ".sig").unlink(missing_ok=True)
            subprocess.run(["ssh-keygen", "-q", "-Y", "sign", "-f", str(self.tmp / "key"), "-n", "agentoss-release", str(path)],
                           check=True)

    def serve(self, archive):
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "test", "-f", str(self.tmp / "key")], check=True)
        self.offer("v0.0.1", archive)

        handler = functools.partial(Quiet, directory=str(self.served))
        handler.extensions_map = {"": "text/plain"}
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.site = f"http://127.0.0.1:{server.server_address[1]}"

        public = " ".join((self.tmp / "key.pub").read_text().split()[:2])
        signer = f"'release@agentoss.org namespaces=\"agentoss-release\" {public}'"
        for name, var in (("install.sh", "ALLOWED_SIGNERS_CONTENT="), ("install.ps1", "$AllowedSigners = ")):
            text = (REPO / "install" / name).read_text(encoding="utf-8")
            text, n = re.subn("^" + re.escape(var) + "(?:@'\n[^']*\n'@|'[^']*')$", lambda _: var + signer, text, flags=re.M)
            assert n == 1, name
            if name == "install.ps1":
                text, n = re.subn(r'^\$BaseUrl = ".*"$', f'$BaseUrl = "{self.site}"', text, flags=re.M)
                assert n == 1, name
            (self.served / name).write_text(text, encoding="utf-8", newline="\n")

    def shell(self, command, powershell="powershell"):
        if WINDOWS:
            fresh_path = "$env:Path = [Environment]::GetEnvironmentVariable('Path','Machine') + ';' + [Environment]::GetEnvironmentVariable('Path','User'); "
            return [powershell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", fresh_path + command + "; exit $LASTEXITCODE"]
        return ["/bin/sh", "-c", command]

    def run(self, command, want=0, timeout=240, online=False, **shell):
        # why: on Windows the server inherits a pipe and holds it open for as long as it runs
        with tempfile.TemporaryFile() as sink:
            done = subprocess.run(self.shell(command, **shell), env=self.online if online else self.env, cwd=self.home, stdin=subprocess.DEVNULL,
                                  stdout=sink, stderr=subprocess.STDOUT, timeout=timeout)
            sink.seek(0)
            out = sink.read().decode("utf-8", "replace")
        # why: the output needed by the assertions can contain generated web credentials
        if want is not None and done.returncode != want:
            fail(f"command exited with {done.returncode}, expected {want}")
        return out

    def start(self, command):
        out = open(self.tmp / "started.log", "ab")
        extra = {} if WINDOWS else {"start_new_session": True}
        return subprocess.Popen(self.shell(command), env=self.env, cwd=self.home, stdin=subprocess.DEVNULL,
                                stdout=out, stderr=subprocess.STDOUT, **extra)

    def stop(self, child):
        if WINDOWS:
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(child.pid)], stdout=subprocess.DEVNULL)
        else:
            os.killpg(child.pid, signal.SIGINT)
        child.wait(timeout=20)

    def install(self, **shell):
        if WINDOWS:
            return self.run(f"irm {self.site}/install.ps1 | iex", want=None, **shell)
        return self.run(f"cat '{self.served}/install.sh' | sh", want=None)


    def uninstall(self):
        if WINDOWS:
            return self.run(f"& ([scriptblock]::Create((irm {self.site}/install.ps1))) -Uninstall -PurgeData")
        return self.run(f"sh '{self.served}/install.sh' --uninstall --purge-data")

    def installed(self):
        return (self.bin / ".tapekeep-receipt").read_text(encoding="utf-8-sig").split("\n")[0].split()[-1]


CURL_STUB = """#!/bin/sh
url= out=
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    https://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
cp "@SERVED@/${url#https://get.tapekeep.dev/}" "$out"
"""


def health():
    try:
        with urllib.request.urlopen(f"{BASE}/healthz", timeout=2) as reply:
            return json.load(reply)
    except OSError:
        return {}


def serving():
    return bool(health())


def wait_for(what, ready, seconds=120):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if ready():
            step(f"ok: {what}")
            return
        time.sleep(0.5)
    fail(f"{what}: not within {seconds} seconds")


def found(pc, word):
    return "1 session(s)" in pc.run(f"tapekeep search {word}", want=None)


def suggested(out):
    after = out.partition("Next steps")[2]
    return [m.group(1).strip() for m in re.finditer(r"^  (\S*tapekeep [^#\r\n]*)#", after, flags=re.M)]


def journey(pc):
    step("install")
    out = pc.install()
    check("Verified OpenSSH signature" in out, "the installer checked the signature and finished")
    check(all((pc.bin / n).is_file() for n in pc.names), "both programs are installed")
    commands = suggested(out)
    up = "tapekeep up" if WINDOWS else "tapekeep up --background"
    check(commands == ["tapekeep audit", up, "tapekeep demo"], "it suggests audit, up and demo")
    audit, up, demo = commands

    step(audit)
    check("claude-code           1" in pc.run(audit), "audit found the session")

    step(up)
    watcher = None
    if WINDOWS:
        watcher = pc.start(up)
        wait_for("up started the archive", serving)
    elif MACOS:
        pc.run(up)
        check(serving(), "up started the archive")
    else:
        # why: this machine deliberately makes systemctl fail, but the archive must still work
        out = pc.run(up, want=2)
        check("NOT recorded in the background" in out, "up reports the unavailable service")
        check("tapekeep up" in out and "keep it open" in out, "up explains how to record in the foreground")
        check(serving(), "the archive started without a background service")
    wait_for("the session can be searched", lambda: found(pc, "firstmarker"))
    if watcher:
        with open(pc.log, "a", encoding="utf-8", newline="\n") as log:
            log.write(session_line(2, "secondmarker please"))
        wait_for("up noticed a new line", lambda: found(pc, "secondmarker"))
        out = pc.install()
        check("is in use" in out, "installing over a running Tapekeep says what to close")
        out = pc.run("tapekeep up --background", want=1)
        check("keep that window open" in out, "--background says what to do instead")
        subprocess.run(["taskkill", "/F", "/IM", "tapekeep.exe"], check=True)
        watcher.wait(timeout=20)
        check(serving(), "the archive runs on without the watcher")
    pc.run("tapekeep down")
    wait_for("down stopped the archive", lambda: not serving())

    step(demo)
    child = pc.start(demo)
    wait_for("the demo is up", serving)
    pc.stop(child)
    wait_for("the demo is gone", lambda: not serving())

    step("uninstall with the installer, while the archive runs")
    pc.run("tapekeep up --once")
    check(serving(), "the archive runs again")
    pc.uninstall()
    check(not serving(), "the archive was stopped")
    nothing_left(pc)

    step("install again, then remove it with its own command")
    newer = {"powershell": "pwsh"} if WINDOWS else {}
    check("Verified OpenSSH signature" in pc.install(**newer), "installed again")
    pc.run("tapekeep up --once")
    pc.run("tapekeep uninstall --purge-data")
    check(not serving(), "the archive was stopped")
    nothing_left(pc)


def with_another_daemon(pc, archive):
    # why: the server is started again only if its program changed
    folder = pc.tmp / "another"
    folder.mkdir()
    shutil.unpack_archive(archive, folder)
    daemon = folder / pc.names[1]
    if MACOS:
        # why: a Mac refuses a program whose signature doesn't match its bytes
        subprocess.run(["codesign", "--force", "--sign", "-", "--identifier", "tapekeepd.another", str(daemon)], check=True)
    else:
        with open(daemon, "ab") as program:
            program.write(b"\n")
    changed = pc.tmp / archive.name
    if WINDOWS:
        with zipfile.ZipFile(changed, "w", zipfile.ZIP_DEFLATED) as out:
            for file in folder.iterdir():
                out.write(file, file.name)
    else:
        with tarfile.open(changed, "w:gz") as out:
            out.add(folder, ".")
    return changed


def updates(pc, archive):
    # why: PowerShell 7 hands its module folders on, and the update then starts the older Windows PowerShell
    newer = {"powershell": "pwsh"} if WINDOWS else {}

    def update():
        out = pc.run("tapekeep update", want=None, online=True, **newer)
        step("tapekeep update says:\n" + out.strip())
        return out

    step("update to the newest public version, from the real download server")
    pc.install()
    check(pc.installed() == "v0.0.1", "the version to update from is installed")
    update()
    now = pc.installed()
    check(re.fullmatch(r"v\d+\.\d+\.\d+", now) and now != "v0.0.1", f"the receipt names {now}")
    check(now.removeprefix("v") in pc.run("tapekeep --version"), f"the program is {now}")
    # why: the older program that is there now doesn't know the files of a newer update
    pc.uninstall()
    nothing_left(pc)

    step("an update starts the server again")
    pc.install()
    pc.run("tapekeep up --background" if MACOS else "tapekeep up --once")
    wait_for("the server of the old version runs", serving)
    before = health()
    pc.offer("v99.0.0", with_another_daemon(pc, archive))
    if WINDOWS:
        pc.run(f"& ([scriptblock]::Create((irm {pc.site}/install.ps1))) -UpdateTo v99.0.0")
    else:
        pc.run(f"sh '{pc.served}/install.sh' --update-to v99.0.0")
    check(pc.installed() == "v99.0.0", "a newer version was put beside the running server")
    out = update()
    check("Nothing was changed" in out and pc.installed() == "v99.0.0", "an older public version doesn't replace it")
    wait_for("the server runs the new program", lambda: health().get("binary_sha256") not in (None, before["binary_sha256"]))
    check(health()["pid"] != before["pid"], "it is a new process")
    pc.run("tapekeep uninstall --purge-data")
    check(not serving(), "the archive was stopped")
    nothing_left(pc)


def nothing_left(pc):
    if WINDOWS:
        path = pc.run("[Environment]::GetEnvironmentVariable('Path','User')", want=None)
        check(str(pc.bin) not in path, "the user PATH is as it was")
    ours = [p for p in pc.home.rglob("*") if p.is_file() and "tapekeep" in str(p.relative_to(pc.home)).lower()]
    check(not ours, f"no Tapekeep file is left behind {[str(p) for p in ours]}")
    check(pc.log.is_file(), "the user's own session is still there")


def main():
    args = [a for a in sys.argv[1:] if a != "--offline"]
    if len(args) != 1:
        fail("usage: installer-real.py [--offline] <release archive>")
    archive = pathlib.Path(args[0]).resolve()
    if (WINDOWS or MACOS) and os.environ.get("GITHUB_ACTIONS") != "true":
        fail("this changes the user PATH or launchd services, so on Windows and macOS it only runs on a CI machine")
    if serving():
        fail(f"something already answers on {BASE}")
    with tempfile.TemporaryDirectory(prefix="tk-real-", ignore_cleanup_errors=True) as tmp:
        pc = Machine(pathlib.Path(tmp).resolve(), archive)
        try:
            journey(pc)
            if "--offline" in sys.argv:
                step("NOT CHECKED: tapekeep update, because it needs the real download server")
            else:
                updates(pc, archive)
        finally:
            # why: cleanup can print the same credentials when the server fails
            if (pc.bin / pc.names[0]).is_file():
                subprocess.run([str(pc.bin / pc.names[0]), "down"], env=pc.env, check=False,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    step("OK")


main()
