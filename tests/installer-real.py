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
import tempfile
import threading
import time
import urllib.request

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
        else:
            stub = tmp / "stub"
            stub.mkdir()
            self.write_stub(stub / "curl", CURL_STUB.replace("@SERVED@", str(self.served)))
            if not MACOS:
                self.write_stub(stub / "systemctl", "#!/bin/sh\nexit 1\n")
            self.bin = self.home / ".local" / "bin"
            self.names = ("tapekeep", "tapekeepd")
            self.env.update(HOME=str(self.home), SHELL="/bin/sh", PATH=f"{self.bin}:{stub}:/usr/bin:/bin:/usr/sbin:/sbin",
                            GH_CONFIG_DIR=str(tmp / "gh"))

    @staticmethod
    def write_stub(path, text):
        path.write_text(text)
        path.chmod(0o755)

    def serve(self, archive):
        release = self.served / "v0.0.1"
        release.mkdir(parents=True)
        target = TARGETS[(platform.system(), platform.machine())]
        name = f"tapekeep-{target}" + (".zip" if WINDOWS else ".tar.gz")
        shutil.copy(archive, release / name)
        digest = hashlib.sha256((release / name).read_bytes()).hexdigest()
        (release / "SHA256SUMS").write_text(f"{digest}  {name}\n", newline="\n")
        (self.served / "releases.json").write_text('{"latest": "v0.0.1"}\n', newline="\n")

        key = self.tmp / "key"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "test", "-f", str(key)], check=True)
        for path in (release / "SHA256SUMS", self.served / "releases.json"):
            subprocess.run(["ssh-keygen", "-q", "-Y", "sign", "-f", str(key), "-n", "agentoss-release", str(path)],
                           check=True)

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

    def run(self, command, want=0, timeout=60, **shell):
        # why: on Windows the server inherits a pipe and holds it open for as long as it runs
        with tempfile.TemporaryFile() as sink:
            done = subprocess.run(self.shell(command, **shell), env=self.env, cwd=self.home, stdin=subprocess.DEVNULL,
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


def serving():
    try:
        with urllib.request.urlopen(f"{BASE}/healthz", timeout=2) as reply:
            return reply.status == 200
    except OSError:
        return False


def wait_for(what, ready, seconds=40):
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
    if WINDOWS:
        pc.run(f"& ([scriptblock]::Create((irm {pc.site}/install.ps1))) -Uninstall -PurgeData")
    else:
        pc.run(f"sh '{pc.served}/install.sh' --uninstall --purge-data")
    check(not serving(), "the archive was stopped")
    nothing_left(pc)

    step("install again, then remove it with its own command")
    newer = {"powershell": "pwsh"} if WINDOWS else {}
    check("Verified OpenSSH signature" in pc.install(**newer), "installed again")
    pc.run("tapekeep up --once")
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
    if len(sys.argv) != 2:
        fail("usage: installer-real.py <release archive>")
    if (WINDOWS or MACOS) and os.environ.get("GITHUB_ACTIONS") != "true":
        fail("this changes the user PATH or launchd services, so on Windows and macOS it only runs on a CI machine")
    if serving():
        fail(f"something already answers on {BASE}")
    with tempfile.TemporaryDirectory(prefix="tk-real-", ignore_cleanup_errors=True) as tmp:
        pc = Machine(pathlib.Path(tmp).resolve(), pathlib.Path(sys.argv[1]).resolve())
        try:
            journey(pc)
        finally:
            # why: cleanup can print the same credentials when the server fails
            if (pc.bin / pc.names[0]).is_file():
                subprocess.run([str(pc.bin / pc.names[0]), "down"], env=pc.env, check=False,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    step("OK")


main()
