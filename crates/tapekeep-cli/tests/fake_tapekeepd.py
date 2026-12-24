#!/usr/bin/env python3
import fcntl
import hashlib
import hmac
import json
import os
import secrets
import signal
import socket
import sys
import threading
import time

with open(sys.argv[0], "rb") as program:
    PROGRAM = hashlib.sha256(program.read()).hexdigest()
HEALTH = {"ok": True, "service": "tapekeepd", "backend": "sqlite-wal", "binary_sha256": PROGRAM}
home = os.environ["HOME"]
db, command = sys.argv[2], sys.argv[3]
key = secrets.token_hex(32)


def read_message(stream):
    head = b""
    while not head.endswith(b"\r\n\r\n"):
        line = stream.readline()
        if not line:
            return None
        head += line
    fields = [line.split(b":", 1) for line in head.lower().split(b"\r\n") if b":" in line]
    size = dict(fields).get(b"content-length", b"0")
    return head + stream.read(int(size))


def health(question, port):
    path = question.split(b" ")[1].decode()
    nonce = path.partition("?nonce=")[2]
    text = f"tapekeepd\n127.0.0.1:{port}\n{nonce}"
    proof = hmac.new(key.encode(), text.encode(), hashlib.sha256).hexdigest()
    body = json.dumps({**HEALTH, "proof": proof}).encode()
    return b"HTTP/1.1 200 OK\r\ncontent-length: %d\r\n\r\n%s" % (len(body), body)


def answer(conn, port):
    backend = os.path.join(home, f"backend-{port}")
    try:
        with conn, conn.makefile("rb") as stream:
            while question := read_message(stream):
                if question.startswith(b"POST /v1/ingest"):
                    open(os.path.join(home, "got-chats"), "w").close()
                if question.startswith(b"GET /healthz") or not os.path.exists(backend):
                    conn.sendall(health(question, port))
                    continue
                with open(backend) as file:
                    target = socket.create_connection(("127.0.0.1", int(file.read())))
                with target, target.makefile("rb") as answers:
                    target.sendall(question)
                    conn.sendall(read_message(answers))
    except (OSError, TypeError):
        pass


def upgrade():
    notes = os.path.join(home, "upgrade")
    if os.path.exists(notes):
        with open(notes) as file:
            notice, seconds, failure = file.read().split("\n")
        print(notice, file=sys.stderr, flush=True)
        with open(f"{db}.upgrade.lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            time.sleep(float(seconds))
        if failure:
            sys.exit(failure)


def start_slowly():
    with open(os.path.join(home, "starts"), "a") as file:
        file.write(f"{os.getpid()}\n")
    slow = os.path.join(home, "slow")
    if os.path.exists(slow):
        with open(slow) as file:
            seconds, failure = file.read().split("\n")
        time.sleep(float(seconds))
        if failure:
            sys.exit(failure)


def serve(port):
    start_slowly()
    upgrade()
    try:
        lock = open(f"{os.path.realpath(db)}.server.lock", "w")
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit("the archive already has a running server")
    except OSError:
        pass
    listener = socket.socket()
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(("127.0.0.1", port))
    listener.listen(64)
    serving = os.path.join(home, f"serving-{port}")
    own = f"{os.path.realpath(db)}.server"
    run_by = os.environ.get("TAPEKEEP_STARTED_BY", "service" if "TAPEKEEPD_SERVICE" in os.environ else "hand")
    if os.path.exists(os.path.join(home, "no-server-file")):
        print(f"could not write {own}", file=sys.stderr, flush=True)
    else:
        with open(f"{own}.new", "w", opener=lambda path, flags: os.open(path, flags, 0o600)) as file:
            file.write(f"{os.getpid()}\n127.0.0.1:{port}\n{key}\n{run_by}\n")
        os.rename(f"{own}.new", own)

    def stop(*_):
        if os.path.exists(own):
            os.unlink(own)
        if os.path.exists(os.path.join(home, "stops-slowly")):
            time.sleep(0.7)
            lock.close()
            time.sleep(0.7)
        os.unlink(serving)
        os._exit(0)

    signal.signal(signal.SIGTERM, stop)
    if os.path.exists(os.path.join(home, "stubborn")):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    with open(serving, "w") as file:
        file.write(str(os.getpid()))
    threading.Thread(target=accept, args=(listener, port), daemon=True).start()
    while os.path.exists(serving):
        time.sleep(0.05)


def accept(listener, port):
    while True:
        conn, _ = listener.accept()
        threading.Thread(target=answer, args=(conn, port), daemon=True).start()


if command == "init":
    open(db, "w").close()
elif command == "token":
    print("token   : tk_ing_local" if "ingest" in sys.argv else "token   : tk_exp_local")
elif command == "serve":
    serve(int(sys.argv[5].rsplit(":", 1)[1]))
