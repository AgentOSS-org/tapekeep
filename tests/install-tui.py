#!/usr/bin/env python3
"""Installs Tapekeep over a slow link and verifies the direct `tapekeep setup` TUI handoff.

    python3 -IB tests/install-tui.py                     stand-in programs, as big as the budget
    python3 -IB tests/install-tui.py --bins DIR          the real programs, and the setup TUI it opens

A web server on this computer sends the release at --mbit with --rtt milliseconds of delay. It signs
with a key made for this run, and a copy of install.sh trusts only that key. Everything happens in a
temporary folder with an isolated HOME, and nothing is saved: setup is always left with Ctrl+C or Esc.
"""
import argparse
import concurrent.futures
import fcntl
import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import pty
import re
import select
import shutil
import ssl
import struct
import subprocess
import sys
import tarfile
import tempfile
import termios
import threading
import time

REPO = Path(__file__).resolve().parents[1]
INSTALLER = REPO / "install/install.sh"
LIMIT = 15.0
BUDGET = 12_000_000
REVIEW_READY_MARKER = "Set up · 1 of 2"
REVIEW_EXPECTED = ("installed, signature verified", "Set up · 1 of 2", "↵ select")

MACHINES = {
    "Linux:x86_64": "x86_64-unknown-linux-gnu",
    "Linux:aarch64": "aarch64-unknown-linux-gnu",
    "Darwin:arm64": "aarch64-apple-darwin",
    "Darwin:x86_64": "x86_64-apple-darwin",
}


def check(is_right, what, seen=""):
    if not is_right:
        raise SystemExit("FAIL: %s\n%s" % (what, seen[-3000:]))


class Link(http.server.ThreadingHTTPServer):
    """Sends files over TLS as slowly as asked."""

    daemon_threads = True

    def __init__(self, folder, cert, mbit, rtt):
        self.folder, self.rtt, self.rate = folder, rtt / 1000, mbit * 1e6 / 8
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.load_cert_chain(cert)
        self.lock, self.free_at, self.connections = threading.Lock(), 0.0, 0
        super().__init__(("127.0.0.1", 0), Answer)
        threading.Thread(target=self.serve_forever, daemon=True).start()
        self.url = "https://localhost:%d" % self.server_port

    def wait_for(self, size):
        with self.lock:
            now = time.monotonic()
            self.free_at = max(self.free_at, now) + size / self.rate
            wait = self.free_at - now
        time.sleep(max(0, wait))

    def handle_error(self, request, address):
        pass


class Answer(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        time.sleep(2 * self.server.rtt)
        self.server.connections += 1
        self.request = self.server.context.wrap_socket(self.request, server_side=True)
        super().setup()

    def do_GET(self):
        time.sleep(self.server.rtt)
        path = self.server.folder / self.path.lstrip("/")
        if not path.is_file():
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        data = path.read_bytes()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        for start in range(0, len(data), 16384):
            chunk = data[start:start + 16384]
            self.server.wait_for(len(chunk))
            try:
                self.wfile.write(chunk)
                self.wfile.flush()
            except BrokenPipeError:
                return

    def log_message(self, *args):
        pass


def product():
    text = INSTALLER.read_text()
    match = re.search(r'"https://get\.([a-z0-9-]+)\.dev"', text)
    check(match, "cannot find the product's name in %s" % INSTALLER)
    return match.group(1), text


def programs():
    match = re.search(r"linux_bins\s*=\s*\[([^\]]+)\]", (REPO / "release.toml").read_text())
    check(match, "cannot find linux_bins in release.toml")
    return re.findall(r'"([^"]+)"', match.group(1))


def make_key(work):
    run = lambda *args: subprocess.run(args, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    run("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "test", "-f", str(work / "key"))
    pub = (work / "key.pub").read_text().strip()
    (work / "signers").write_text('release@agentoss.org namespaces="agentoss-release" %s\n' % pub)
    run("openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
        "-keyout", str(work / "tls.pem"), "-out", str(work / "tls.pem"), "-days", "1", "-nodes",
        "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1")


def sign(work, path):
    sig = Path(str(path) + ".sig")
    if sig.exists():
        sig.unlink()
    subprocess.run(["ssh-keygen", "-q", "-Y", "sign", "-f", str(work / "key"), "-n", "agentoss-release", str(path)],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def version_of(program):
    said = subprocess.run([str(program), "--version"], check=True, capture_output=True, text=True).stdout.strip()
    match = re.search(r"([0-9]+\.[0-9]+\.[0-9A-Za-z.-]*)", said)
    check(match, "cannot read the version from %r" % said)
    return "v" + match.group(1)


def make_release(work, slug, names, bins, kinds, version):
    target = MACHINES["%s:%s" % (platform.system(), platform.machine())]
    folder = Path(tempfile.mkdtemp(prefix="rel-", dir=work))
    stage, out = folder / "stage", folder / version
    stage.mkdir()
    out.mkdir()
    for name in names:
        dest = stage / name
        if bins:
            shutil.copy2(Path(bins) / name, dest)
        else:
            dest.write_text("#!/bin/sh\necho '%s %s'\n" % (name, version[1:]))
            dest.chmod(0o755)
    if not bins:
        (stage / ".pad").write_bytes(os.urandom(BUDGET // 2))
    artifacts, sums = [], []
    for kind in kinds:
        archive = "%s-%s.tar.%s" % (slug, target, kind)
        with tarfile.open(out / archive, "w:" + kind) as tar:
            for item in sorted(stage.iterdir()):
                tar.add(item, arcname=item.name)
        digest = hashlib.sha256((out / archive).read_bytes()).hexdigest()
        sums.append("%s  %s\n" % (digest, archive))
        artifacts.append({"name": archive, "path": "%s/%s" % (version, archive), "sha256": digest})
    (out / "SHA256SUMS").write_text("".join(sums))
    sign(work, out / "SHA256SUMS")
    (folder / "releases.json").write_text(json.dumps({"schema": 1, "latest": version,
                                                      "releases": [{"version": version, "artifacts": artifacts}]}))
    sign(work, folder / "releases.json")
    return folder


def installer_for(work, server, text, slug):
    signers = (work / "signers").read_text().strip()
    changed = text.replace('"https://get.%s.dev"' % slug, '"%s"' % server.url)
    changed = changed.replace('"get.%s.dev"' % slug, '"%s"' % server.url.split("//")[1])
    changed = re.sub(r"ALLOWED_SIGNERS_CONTENT='[^']*'", "ALLOWED_SIGNERS_CONTENT='%s'" % signers, changed, count=1)
    check(changed != text, "could not rewrite install.sh for the local test server")
    script = Path(tempfile.mkdtemp(prefix="sh-", dir=work)) / "install.sh"
    script.write_text(changed)
    return script


def new_home(work):
    home = Path(tempfile.mkdtemp(prefix="home-", dir=work))
    env = {
        "HOME": str(home),
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "TERM": "xterm-256color",
        "COLORTERM": "truecolor",
        "LANG": "en_US.UTF-8",
        "SHELL": "/bin/bash",
        "CURL_CA_BUNDLE": str(work / "tls.pem"),
        "USER": "tester",
    }
    return home, env


class Terminal:
    def __init__(self, command, env, size=(19, 160)):
        self.began, self.got, self.pieces = time.monotonic(), b"", []
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.read(0, 1)
            os.execvpe(command[0], command, env)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", *size, 0, 0))
        self.before = termios.tcgetattr(self.fd)
        os.write(self.fd, b"\n")

    def read(self, wait=0.05):
        if not select.select([self.fd], [], [], wait)[0]:
            return True
        try:
            piece = os.read(self.fd, 65536)
        except OSError:
            return False
        self.got += piece
        self.pieces.append((time.monotonic() - self.began, piece))
        return bool(piece)

    def until(self, what, limit=30.0):
        while time.monotonic() - self.began < limit:
            is_open = self.read()
            if what in seen(self.got):
                return time.monotonic() - self.began
            if not is_open:
                break
        check(False, "the terminal never showed %r" % what, seen(self.got))

    def settle(self, quiet=0.35):
        while True:
            count = len(self.got)
            self.read(quiet)
            if len(self.got) == count:
                return

    def press(self, keys):
        os.write(self.fd, keys)

    def end(self, limit=30.0):
        while time.monotonic() - self.began < limit and self.read():
            pass
        try:
            is_whole = termios.tcgetattr(self.fd)[:4] == self.before[:4]
        except termios.error:
            is_whole = False
        code = os.waitstatus_to_exitcode(os.waitpid(self.pid, 0)[1])
        return code, is_whole


def seen(raw):
    text = re.sub(rb"\x1b\][^\x07]*\x07|\x1b\[[0-9;?]*[A-Za-z]", b"", raw)
    return text.decode("utf-8", "replace")


def frame(raw, rows):
    last = raw.rsplit(b"\x1b[?2026h", 1)[-1].split(b"\x1b[?2026l")[0]
    shown = [""] * rows
    for row, text in re.findall(rb"\x1b\[(\d+);1H((?:[^\x1b]|\x1b\[[0-9;]*m)*)", last):
        check(int(row) <= rows, "a row outside of the window")
        shown[int(row) - 1] = seen(text)
    return shown


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bins", help="folder with the real programs")
    parser.add_argument("--mbit", type=float, default=10)
    parser.add_argument("--rtt", type=float, default=80)
    args = parser.parse_args()
    slug, text = product()
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        make_key(work)
        version = version_of(Path(args.bins).resolve() / slug) if args.bins else "v9.9.9"
        both = make_release(work, slug, programs(), args.bins, ["gz", "xz"], version)
        old = make_release(work, slug, programs(), args.bins, ["gz"], version)
        size = {kind: next(both.glob("v*/*.tar." + kind)).stat().st_size for kind in ("gz", "xz")}
        check(max(size.values()) <= BUDGET, "the download is %d bytes, over the budget of %d" % (max(size.values()), BUDGET))

        def link(folder, mbit=args.mbit, rtt=args.rtt, ver=version):
            server = Link(Path(tempfile.mkdtemp(prefix="www-", dir=work)), work / "tls.pem", mbit, rtt)
            (server.folder / ver).symlink_to(folder / ver)
            index = json.loads((folder / "releases.json").read_text())
            index["download_host"] = server.url.split("//")[1]
            (server.folder / "releases.json").write_text(json.dumps(index, indent=2))
            sign(work, server.folder / "releases.json")
            return server

        def plain(folder, name, arguments=(), extra=None, in_terminal=False):
            server = link(folder)
            home, env = new_home(work)
            env.update(extra or {})
            command = ["sh", str(installer_for(work, server, text, slug)), *arguments]
            began = time.monotonic()
            if in_terminal:
                screen = Terminal(command, env)
                code, _ = screen.end()
                said = screen.got.decode()
            else:
                run = subprocess.run(command, env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                                     timeout=60)
                code, said = run.returncode, run.stdout + run.stderr
            took = time.monotonic() - began
            check(code == 0, "%s: exit %d" % (name, code), said)
            check((home / ".local/bin" / slug).is_file(), name + ": nothing was installed")
            check("\x1b" not in said, name + ": plain text has control codes", repr(said))
            if "--no-run-demo" not in arguments:
                check("%s setup" % slug in said, name + ": it does not say what comes next", said)
            check(took < LIMIT, "%s: %.1f s" % (name, took))
            check(server.connections <= 2, "%s: %d connections" % (name, server.connections))
            return "%-34s %5.1f s, %d connections, plain text" % (name, took, server.connections)

        def forged():
            folder = work / "forged"
            shutil.copytree(both, folder)
            for archive in folder.glob("v*/*.tar.*"):
                data = bytearray(archive.read_bytes())
                data[-20] ^= 1
                archive.write_bytes(data)
            home, env = new_home(work)
            run = subprocess.run(["sh", installer_for(work, link(folder, 200, 1), text, slug)], env=env,
                                 stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60)
            check(run.returncode != 0 and "mismatch" in run.stderr, "a changed archive was accepted", run.stderr)
            check(not (home / ".local/bin" / slug).exists(), "a changed archive was installed")
            return "%-34s refused" % "changed archive"

        def person(size, keys, name):
            home, env = new_home(work)
            screen = Terminal(["sh", str(installer_for(work, link(both), text, slug))], env, size)
            ready = screen.until("installed")
            shown = screen.until(REVIEW_READY_MARKER)
            check(shown < LIMIT, "the setup came after %.1f s" % shown)
            for sign_text in ("✓ downloaded", "✓ signature", "✓ checksum", "✓ installed"):
                check(sign_text in seen(screen.got), "no '%s'" % sign_text, seen(screen.got))
            screen.settle()
            first = frame(screen.got, size[0])
            whole = "\n".join(first)
            for part in (slug + " " + version[1:], *REVIEW_EXPECTED):
                check(part in whole, "the review screen has no '%s'" % part, whole)
            check(all(len(row) <= size[1] for row in first), "a row is too wide", whole)
            for _ in range(20):
                screen.press(b"\x1b[B")
            screen.settle()
            check([bool(row) for row in frame(screen.got, size[0])[:11]] == [bool(row) for row in first[:11]],
                  "twenty arrow keys changed the layout", "\n".join(frame(screen.got, size[0])))
            screen.press(keys)
            code, is_whole = screen.end()
            check(code == 0, "the installer ended with %d" % code, seen(screen.got))
            check(is_whole, "the terminal was left in another mode")
            inside, after = screen.got.rsplit(b"\x1b[?1049l", 1)
            check(inside.count(b"\x1b[?1049h") == 1, "the alternate screen was entered more than once")
            check(inside.endswith(b"\x1b[0m\x1b[?7h\x1b[?25h"), "colours, wrapping or the cursor stayed changed")
            check("%s setup" % slug in seen(after) and "export PATH=" in seen(after), "no way back", seen(after))
            check(not (home / ".config" / slug).exists(), "something was saved on cancel")
            check(not (home / ".bashrc").exists(), "shell profile was modified on cancel")
            return "%-34s installed %.1f s, setup %.1f s" % (name, ready, shown)

        def again():
            home, env = new_home(work)
            # Install v0.0.1 first via --no-run-demo so the receipt proves ownership cleanly
            older = make_release(work, slug, programs(), args.bins, ["xz"], "v0.0.1")
            subprocess.run(["sh", str(installer_for(work, link(older, 200, 1, ver="v0.0.1"), text, slug)), "--no-run-demo"],
                           env=env, stdin=subprocess.DEVNULL, check=True, capture_output=True)
            screen = Terminal(["sh", str(installer_for(work, link(both), text, slug))], env)
            code, is_whole = screen.end()
            said = seen(screen.got)
            check(code == 0 and is_whole, "an update: exit %d" % code, said)
            check("✓ updated" in said, "an update did not print updated tick", said)
            check(b"\x1b[?1049h" not in screen.got, "an update started the setup")
            return "%-34s updated, no setup" % "a person with an older version"

        names = ["xz, %d KB" % (size["xz"] / 1000), "gz only, %d KB" % (size["gz"] / 1000)]
        cases = [lambda: plain(both, names[0]), lambda: plain(old, names[1]), forged, again,
                 lambda: plain(both, "CI=1 in a terminal", extra={"CI": "1"}, in_terminal=True),
                 lambda: plain(both, "NO_COLOR=1 in a terminal", extra={"NO_COLOR": "1"}, in_terminal=True),
                 lambda: plain(both, "TERM=dumb in a terminal", extra={"TERM": "dumb"}, in_terminal=True),
                 lambda: plain(both, "--no-run-demo in a terminal", ["--no-run-demo"], in_terminal=True)]
        if args.bins:
            cases += [lambda: person((19, 160), b"\x03", "setup at 160x19, Ctrl+C"),
                      lambda: person((28, 90), b"\x1b", "setup at 90x28, Esc")]
        print("%s over %g Mbit/s with %g ms delay" % (slug, args.mbit, args.rtt))
        with concurrent.futures.ThreadPoolExecutor() as pool:
            for line in [pool.submit(case) for case in cases]:
                print("  ok  " + line.result())


if __name__ == "__main__":
    main()
