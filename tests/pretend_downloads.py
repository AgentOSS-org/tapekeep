#!/usr/bin/env python3
import datetime
import hashlib
import http.server
import json
import os
import pathlib
import platform
import re
import shutil
import ssl
import subprocess
import sys
import time

USE = """pretend_downloads.py: a pretend https://get.tapekeep.dev on this machine, with a throwaway signing key. Same layout as the real one.
  pretend_downloads.py key DIR REPO              make the keys if missing and put the signing key into install.sh and install.ps1 of REPO
  pretend_downloads.py serve DIR PORT            serve until stopped
  pretend_downloads.py publish DIR REPO VERSION ARCHIVE   put a release up as the newest"""
HOST, SLUG = "get.tapekeep.dev", "tapekeep"
WINDOWS, MACOS = os.name == "nt", sys.platform == "darwin"
TARGETS = {("Darwin", "arm64"): "aarch64-apple-darwin", ("Darwin", "x86_64"): "x86_64-apple-darwin", ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
           ("Linux", "aarch64"): "aarch64-unknown-linux-gnu", ("Windows", "AMD64"): "x86_64-pc-windows-msvc"}
TARGET = TARGETS[(platform.system(), platform.machine())]
ARCHIVE = f"{SLUG}-{TARGET}" + (".zip" if WINDOWS else ".tar.gz")
TEXT = "text/plain; charset=utf-8"
TYPES = {"install.sh": TEXT, "install.ps1": TEXT, "allowed-signers": TEXT, "releases.json.sig": TEXT, "releases.json": "application/json; charset=utf-8"}


def run(*command, **more):
    done = subprocess.run([str(c) for c in command], capture_output=True, text=True, **more)
    if done.returncode:
        raise SystemExit(f"shop: {command[0]} failed: {done.stderr.strip()[-600:]}")
    return done.stdout


def signer(shop):
    return 'release@agentoss.org namespaces="agentoss-release" ' + " ".join((shop / "key.pub").read_text().split()[:2])


def keys(shop):
    if (shop / "tls.crt").exists():
        return
    (shop / "web").mkdir(parents=True, exist_ok=True)
    run("ssh-keygen", "-q", "-t", "ecdsa", "-N", "", "-C", "pretend", "-f", shop / "key")
    (shop / "ca.cnf").write_text("[req]\ndistinguished_name=n\nprompt=no\nx509_extensions=e\n[n]\nCN=pretend-get\n[e]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n")
    (shop / "tls.cnf").write_text(f"[req]\ndistinguished_name=n\nprompt=no\n[n]\nCN={HOST}\n")
    (shop / "tls.ext").write_text(f"subjectAltName=DNS:{HOST}\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n")
    run("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-sha256", "-days", "30", "-config", shop / "ca.cnf", "-keyout", shop / "ca.key", "-out", shop / "ca.crt")
    run("openssl", "req", "-newkey", "rsa:2048", "-nodes", "-config", shop / "tls.cnf", "-keyout", shop / "tls.key", "-out", shop / "tls.csr")
    run("openssl", "x509", "-req", "-sha256", "-in", shop / "tls.csr", "-CA", shop / "ca.crt", "-CAkey", shop / "ca.key", "-CAcreateserial", "-days", "30",
        "-extfile", shop / "tls.ext", "-out", shop / "tls.crt")


def stamp(shop, repo):
    for name, pattern in (("install.sh", r"(ALLOWED_SIGNERS_CONTENT=')[^']*(')"), ("install.ps1", r"(\$AllowedSigners = @'\r?\n).*?(\r?\n'@)")):
        path = repo / "install" / name
        text, n = re.subn(pattern, lambda m: m[1] + signer(shop) + m[2], path.read_bytes().decode("utf-8"), count=1, flags=re.S)
        if n != 1:
            raise SystemExit(f"shop: no signing key found in {path}")
        path.write_bytes(text.encode("utf-8"))


def sign(shop, path):
    sig = path.with_name(path.name + ".sig")
    sig.unlink(missing_ok=True)
    run("ssh-keygen", "-Y", "sign", "-f", shop / "key", "-n", "agentoss-release", path)


def order(version):
    m = re.fullmatch(r"v(\d+)\.(\d+)\.(\d+)(?:-rc\.(\d+))?", version)
    return tuple(int(x) for x in m.groups()[:3]) + (int(m[4]) if m[4] else 10**9,)


def latest(shop, version):
    web, releases = shop / "web", []
    for v in sorted((p.name for p in web.iterdir() if p.name.startswith("v")), key=order, reverse=True):
        files = [line.split() for line in (web / v / "SHA256SUMS").read_text().splitlines()]
        releases.append({"version": v, "published_ts": int((web / v / "SHA256SUMS").stat().st_mtime), "checksums_path": f"{v}/SHA256SUMS",
                         "signature_path": f"{v}/SHA256SUMS.sig",
                         "artifacts": [{"name": name, "path": f"{v}/{name}", "sha256": digest, "bytes": (web / v / name).stat().st_size} for digest, name in files]})
    doc = {"domain": "tapekeep.dev", "download_host": HOST, "latest": version, "published_ts": int(time.time()), "releases": releases, "schema": 1, "slug": SLUG}
    (web / "releases.json").write_text(json.dumps(doc, indent=2, sort_keys=True) + "\n", encoding="utf-8", newline="\n")
    sign(shop, web / "releases.json")


def publish(shop, repo, version, archive):
    web, folder = shop / "web", shop / "web" / version
    if folder.exists():
        raise SystemExit(f"shop: {version} is already up, a release is never replaced")
    folder.mkdir()
    shutil.copy(archive, folder / ARCHIVE)
    for name in ("install.sh", "install.ps1"):
        shutil.copy(repo / "install" / name, folder / name)
    others = [f"{SLUG}-{t}" + (".zip" if "windows" in t else ".tar.gz") for t in TARGETS.values()]
    for name in [*others, "sbom.cdx.json", "THIRD_PARTY_LICENSES"]:
        if name != ARCHIVE:
            (folder / name).write_text(f"pretend {name}: whoever installs this took the wrong file\n", newline="\n")
    sums = [f"{hashlib.sha256(f.read_bytes()).hexdigest()}  {f.name}\n" for f in sorted(folder.iterdir())]
    (folder / "SHA256SUMS").write_text("".join(sums), newline="\n")
    sign(shop, folder / "SHA256SUMS")
    (web / "allowed-signers").write_text(signer(shop) + "\n", newline="\n")
    for name in ("install.sh", "install.ps1"):
        if signer(shop) not in (repo / "install" / name).read_text(encoding="utf-8"):
            raise SystemExit(f"shop: {name} still has another key; run 'pretend_downloads.py key' before the build")
        shutil.copy(repo / "install" / name, web / name)
    latest(shop, version)


def offer(shop, repo, releases):
    for old in (shop / "web").iterdir():
        shutil.rmtree(old) if old.is_dir() else old.unlink()
    for version, archive in releases:
        publish(shop, repo, version, archive)


def serve(shop, port):
    class Web(http.server.SimpleHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def __init__(self, *a):
            super().__init__(*a, directory=str(shop / "web"))

        def guess_type(self, path):
            return TYPES.get(os.path.basename(path), "application/zip" if str(path).endswith(".zip") else "binary/octet-stream")

        def copyfile(self, source, out):
            # why: a file named slow in DIR stretches the archive over 6 seconds, as a slow line would
            data = source.read()
            if len(data) < 1000000 or not (shop / "slow").exists():
                return out.write(data)
            step = len(data) // 60 + 1
            for n in range(0, len(data), step):
                out.write(data[n:n + step])
                out.flush()
                time.sleep(.1)

        def list_directory(self, path):
            self.send_error(404)

        def log_message(self, text, *a):
            with open(shop / "web.log", "a") as f:
                f.write(f"{datetime.datetime.now():%H:%M:%S} {text % a}\n")

    server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Web)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(shop / "tls.crt", shop / "tls.key")
    server.socket = tls.wrap_socket(server.socket, server_side=True, do_handshake_on_connect=False)
    server.serve_forever()


if __name__ == "__main__":
    a = sys.argv[1:]
    need = {"key": 3, "serve": 3, "publish": 5}
    if not a or need.get(a[0]) != len(a):
        raise SystemExit(USE)
    folder = pathlib.Path(a[1]).resolve()
    if a[0] == "key":
        keys(folder)
        stamp(folder, pathlib.Path(a[2]))
    elif a[0] == "serve":
        serve(folder, int(a[2]))
    else:
        publish(folder, pathlib.Path(a[2]), a[3], a[4])
