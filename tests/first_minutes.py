#!/usr/bin/env python3
"""first_minutes.py WAY [--version vX.Y.Z] [--shop DIR ARCHIVE REPO]
A new user's first minutes with Tapekeep, typed into a real terminal: install line of the website, first command, web page, search,
stop, start again, uninstall. WAY is sh (Mac, Linux), powershell (5.1), pwsh (7) or cmd.
Without options it takes what https://get.tapekeep.dev gives out now. --shop puts ARCHIVE on a pretend download server with the same address.
It uses the real home folder, so it runs on a CI machine only, or with FIRST_TRY=1 in a throwaway home on Linux."""
import argparse
import datetime
import http.cookiejar
import json
import os
import pathlib
import re
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

import pyte

WINDOWS, MACOS = os.name == "nt", sys.platform == "darwin"
HOME = pathlib.Path.home()
PORT, BASE = 7620, "http://127.0.0.1:7620"
# why: the size that a new window has on each system
WIDE, HIGH = (120, 30) if os.name == "nt" else (80, 24)
CI = os.environ.get("GITHUB_ACTIONS") == "true"
if not CI and (WINDOWS or MACOS or os.environ.get("FIRST_TRY") != "1" or (HOME / ".claude").exists() or str(HOME).count("/") < 3):
    sys.exit("STOP: only on a CI machine, or on Linux with FIRST_TRY=1 and an empty throwaway home")
args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
args.add_argument("way", choices=["sh", "powershell", "pwsh", "cmd"])
args.add_argument("--version")
args.add_argument("--shop", nargs=3)
args = args.parse_args()
SH = "curl -fsSL https://get.tapekeep.dev/install.sh | sh" + (f" -s -- --version {args.version}" if args.version else "")
PS = f"& ([scriptblock]::Create((irm https://get.tapekeep.dev/install.ps1))) -Version {args.version}" if args.version else "irm https://get.tapekeep.dev/install.ps1 | iex"
rows = []
QUESTION = re.compile(r"(\[[Yy]/[Nn]\]|\[[Yy]/[Nn]\]:?|\(y/n\))\s*:?\s*$")
PASSWORD = "purple giraffe 7 kites"
KINDS = [("yes", QUESTION), ("name", re.compile(r"Username \[[^\]]*\]:$")), ("password", re.compile(r"(?:makes one for you|Enter to generate)\):$")), ("again", re.compile(r"(?:password again|Confirm password):$"))]
READY = re.compile(r"^(?:\^C)*(you>|PS [A-Z]:\\.*>|[A-Z]:\\.*>)$")


def row(result, step, seen):
    rows.append({"result": result, "step": step, "seen": seen})
    print(f"### {result:8} {step}: {seen}", flush=True)


def kind_of(line):
    return next((kind for kind, sign in KINDS if sign.search(line)), None)


def note(ok, step, good, bad=None, level="WRONG"):
    row("ok" if ok else level, step, good if ok else (bad or f"NOT: {good}"))
    return ok


def fresh_env():
    if not WINDOWS:
        env = {"HOME": str(HOME), "USER": os.environ.get("USER", "you"), "LOGNAME": os.environ.get("USER", "you"), "TERM": "xterm-256color",
               "LANG": "en_US.UTF-8" if MACOS else "C.UTF-8", "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "SHELL": "/bin/zsh" if MACOS else "/bin/bash"}
        for name in ("TMPDIR", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"):
            if os.environ.get(name):
                env[name] = os.environ[name]
        return env
    import winreg
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("GITHUB", "RUNNER", "ACTIONS", "AGENT", "CI", "PIP", "PYTHON", "HOME", "PSMODULEPATH", "TERM", "MSYS", "MINGW", "SHLVL"))}
    parts = []
    for root, key in ((winreg.HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment"), (winreg.HKEY_CURRENT_USER, "Environment")):
        try:
            with winreg.OpenKey(root, key) as k:
                parts.append(winreg.ExpandEnvironmentStrings(winreg.QueryValueEx(k, "Path")[0]))
        except OSError:
            pass
    for name in [k for k in env if k.upper() == "PATH"]:
        del env[name]
    # why: CI machines put the Unix tools of Git into PATH, a new user's Windows doesn't have them there
    env["PATH"] = ";".join(p for p in ";".join(parts).split(";") if not re.search(r"\\Git\\(bin|usr|mingw)|msys|cygwin", p, re.I))
    return env


class Terminal:
    def __init__(self, name, shell=None):
        self.name, self.lock, self.raw = name, threading.Lock(), []
        login = {"zsh": "/bin/zsh", "bash": "/bin/bash"}.get(shell)
        self.screen = pyte.HistoryScreen(WIDE, HIGH, history=100000, ratio=.5)
        self.stream = pyte.Stream(self.screen)
        shell = shell or args.way
        if WINDOWS:
            import ctypes, winpty
            # why: a program started by a CI service can have Ctrl+C switched off, and hands that on to every program it starts
            ctypes.windll.kernel32.SetConsoleCtrlHandler(None, False)
            command = {"powershell": "powershell.exe -NoLogo", "pwsh": "pwsh.exe -NoLogo", "cmd": "cmd.exe"}[shell]
            env = fresh_env()
            # why: the installer draws with the signs of UTF-8 only in Windows Terminal, which sets this name
            env |= {"WT_SESSION": "first-minutes"} if shell == "pwsh" else {}
            self.child = winpty.PtyProcess.spawn(command, dimensions=(HIGH, WIDE), env=env, cwd=str(HOME))
        else:
            import fcntl, pty, struct, termios
            env = fresh_env()
            env["SHELL"] = login or env["SHELL"]
            self.pid, self.fd = pty.fork()
            if self.pid == 0:
                for name in (signal.SIGINT, signal.SIGTERM, signal.SIGQUIT):
                    signal.signal(name, signal.SIG_DFL)
                os.chdir(HOME)
                # why: a new window is a login shell on a Mac, and a plain one on a Linux desktop
                os.execve(env["SHELL"], [("-" if MACOS else "") + os.path.basename(env["SHELL"])], env)
            fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", HIGH, WIDE, 0, 0))
        threading.Thread(target=self.listen, daemon=True).start()
        time.sleep(4 if WINDOWS else 1.5)
        if not WINDOWS:
            self.send("PS1='you> '; PROMPT=$PS1; clear" if MACOS else "PS1='you> '; clear")
        self.wait_ready(30)
        with self.lock:
            self.screen.history.top.clear()

    def listen(self):
        import codecs
        decode = codecs.getincrementaldecoder("utf-8")("replace").decode
        while True:
            try:
                data = self.child.read(4096) if WINDOWS else decode(os.read(self.fd, 4096))
            except (EOFError, OSError):
                return
            with self.lock:
                self.raw.append(data)
                self.stream.feed(data)
            if "\x1b[6n" in data:
                self.type(f"\x1b[{self.screen.cursor.y + 1};{self.screen.cursor.x + 1}R")

    def type(self, text):
        self.child.write(text) if WINDOWS else os.write(self.fd, text.encode())

    def send(self, line):
        self.type(line + "\r")

    def text(self):
        with self.lock:
            lines = ["".join(line[x].data for x in range(WIDE)) for line in self.screen.history.top] + list(self.screen.display)
        # why: a line that fills the window goes on in the next one, and somebody who copies it gets it in one piece
        return "".join(line if line[-1] != " " else line.rstrip() + "\n" for line in lines).rstrip()

    def last_line(self):
        with self.lock:
            return self.screen.display[self.screen.cursor.y].strip()

    def visible(self):
        with self.lock:
            return "\n".join(self.screen.display)

    def wait_ready(self, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if READY.match(self.last_line()):
                time.sleep(.3)
                if READY.match(self.last_line()):
                    return True
            time.sleep(.1)
        return False

    def run(self, line, seconds=60, until=None, answers={}):
        before, asked, began, answers = self.text(), [], time.monotonic(), dict(answers)
        with self.lock:
            raw_before = len(self.raw)
        before_save, before_keep = before.count("save image"), before.count("keep them")
        self.kinds, typed_at, again = [], began, False
        self.send(line)
        time.sleep(.4)
        how = "nothing"
        while time.monotonic() - began < seconds:
            last = self.last_line()
            now = self.text()
            vis = self.visible()
            with self.lock:
                new_raw = "".join(self.raw[raw_before:])
            if now.count("save image") > before_save and now.count("keep them") > before_keep and "card" not in asked:
                asked.append("card")
                self.kinds.append("card")
                print(f"(card shown {time.monotonic() - typed_at:.1f} s after the last key)", flush=True)
                self.type(answers.get("card", "\r"))
                typed_at = time.monotonic()
                time.sleep(.2)
                continue
            if "Set up · 1 of 2" in new_raw and "Set up · 1 of 2" in vis and "↵ select" in vis and "setup-1" not in asked:
                asked.append("setup-1")
                self.kinds.append("setup-1")
                print(f"(setup 1/2 shown {time.monotonic() - typed_at:.1f} s after the last key)", flush=True)
                self.type(answers.get("setup-1", "\r"))
                typed_at = time.monotonic()
                time.sleep(.2)
                continue
            if "Set up · 2 of 2" in new_raw and "Set up · 2 of 2" in vis and "setup-2" not in asked:
                asked.append("setup-2")
                self.kinds.append("setup-2")
                print(f"(setup 2/2 shown {time.monotonic() - typed_at:.1f} s after the last key)", flush=True)
                self.type(answers.get("setup-2", "\r"))
                typed_at = time.monotonic()
                time.sleep(.2)
                continue
            kind = kind_of(last)
            if kind and last not in asked:
                asked.append(last)
                self.kinds.append(kind)
                print(f"(question '{kind}' {time.monotonic() - typed_at:.1f} s after the last key)", flush=True)
                if kind == "yes":
                    time.sleep(.5)
                # why: a password goes in at once, before the program behind the question can be ready for it
                if kind == "yes":
                    self.type(next((a for word, a in answers.items() if word in last), "\r"))
                elif kind in answers:
                    self.type(answers[kind])
                else:
                    self.type((PASSWORD if kind in ("password", "again") else "") + "\r")
                typed_at = time.monotonic()
                time.sleep(.05)
                continue
            if kind in ("password", "again") and not again and time.monotonic() - typed_at > 15:
                again = True
                row("WRONG", f"keys typed at once at the question '{kind}'", f"got lost, typed again after 15 s: {last}")
                self.type(PASSWORD + "\r")
            if READY.match(last) and self.text() != before:
                time.sleep(.25)
                if READY.match(self.last_line()):
                    how = "prompt"
                    break
            if until and until():
                how = "until"
                break
            time.sleep(.05)
        else:
            self.type("\x03")
        took = time.monotonic() - began
        now = self.text()
        same = next((n for n, (a, b) in enumerate(zip(before, now)) if a != b), min(len(before), len(now)))
        new = now[now.rfind("\n", 0, same) + 1:].strip()
        print(f"\n----- {self.name}: {line}   ({took:.1f} s, ended by: {how})\n{hidden(new)}\n-----", flush=True)
        return how, new, took, asked

    def close(self):
        try:
            self.child.terminate(force=True) if WINDOWS else os.kill(self.pid, 1)
        except OSError:
            pass


def hidden(text):
    text = re.sub(r"tk-[0-9A-Z]{26}-[0-9A-Z]{26}", "tk-(a password of 57 characters, left out here)", text)
    text = re.sub(r"tk_[A-Za-z]+_[A-Za-z0-9_-]{8,}", "tk_(a token, left out here)", text)
    return "\n".join("\n".join(line[n:n + WIDE] for n in range(0, max(len(line), 1), WIDE)) for line in text.split("\n"))


def health():
    try:
        with urllib.request.urlopen(f"{BASE}/healthz", timeout=2) as reply:
            return json.load(reply)
    except (OSError, ValueError):
        return None


def wait(ready, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if ready():
            return True
        time.sleep(.2)
    return False


def sample_chats():
    folder = HOME / ".claude/projects/-Users-you-shop"
    folder.mkdir(parents=True)
    now, repo = datetime.datetime.now(datetime.timezone.utc), HOME / "shop"
    (repo / ".git").mkdir(parents=True)
    (repo / ".git/config").write_text('[remote "origin"]\n\turl = https://github.com/example/shop.git\n')
    made = [("mangrove", "Why does the mangrove import fail on empty rows?", "The parser stops at the first empty row. I changed it to skip them.", datetime.timedelta(hours=2)),
            ("saffron", "Add a saffron theme to the settings page", "Done: the theme is in settings.css and in the menu.", datetime.timedelta(days=1)),
            ("harbour", "Write a test for the harbour login", "The test signs in twice and checks the second session.", datetime.timedelta(days=27))]
    for n, (word, ask, answer, ago) in enumerate(made, 1):
        session, at = f"0000000{n}-0000-4000-8000-000000000000", now - ago
        stamp = lambda s: (at + datetime.timedelta(seconds=s)).strftime("%Y-%m-%dT%H:%M:%S.000Z")
        common = {"sessionId": session, "cwd": str(repo), "version": "2.1.0", "gitBranch": "main", "isSidechain": False, "userType": "external"}
        lines = [common | {"type": "user", "uuid": f"{word}-1", "parentUuid": None, "timestamp": stamp(0), "message": {"role": "user", "content": ask}},
                 common | {"type": "assistant", "uuid": f"{word}-2", "parentUuid": f"{word}-1", "timestamp": stamp(9), "requestId": f"req_{n}",
                           "message": {"id": f"msg_{n}", "type": "message", "role": "assistant", "model": "claude-sonnet-4-5-20250929", "content": [{"type": "text", "text": answer}],
                                       "stop_reason": "end_turn", "usage": {"input_tokens": 1200, "output_tokens": 340, "cache_read_input_tokens": 52000, "cache_creation_input_tokens": 0}}}]
        file = folder / f"{session}.jsonl"
        file.write_text("".join(json.dumps(line) + "\n" for line in lines), encoding="utf-8", newline="\n")
        os.utime(file, (at.timestamp(), at.timestamp()))
    return folder


def web_page(shown):
    try:
        with urllib.request.urlopen(BASE + "/", timeout=10) as reply:
            page = reply.read().decode("utf-8", "replace")
            note(reply.status == 200 and "<html" in page.lower(), "web page", f"answers with a page of {len(page):,} characters at {reply.geturl()}")
    except OSError as e:
        return row("WRONG", "web page", f"does not answer: {e}")
    name, word = re.search(r"handle\s*:\s*(\S+)", shown), re.search(r"password\s*:\s*(\S+)", shown)
    own = re.search(r"(?:Your sign-in: (\S+), with the password you chose|Saved login for (\S+)\.)", shown)
    if own:
        name, word = [own[0], own[1] or own[2]], ["", PASSWORD]
    if not name or not word:
        return row("look", "sign in", "up printed no password, so this test can't sign in with one")
    jar = http.cookiejar.CookieJar()
    web = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar))
    form = urllib.parse.urlencode({"handle": name[1], "password": word[1]}).encode()
    try:
        web.open(urllib.request.Request(BASE + "/login", form, {"Origin": BASE, "Referer": BASE + "/login"}), timeout=10).read()
        page = web.open(BASE + "/v1/sessions?limit=20", timeout=10).read().decode("utf-8", "replace")
        note("mangrove" in page, "sign in", f"the {'chosen' if own else 'printed'} name and password work, and the list has the sample chat")
    except urllib.error.HTTPError as e:
        row("WRONG", "sign in", f"the {'chosen' if own else 'printed'} name and password: HTTP {e.code}")


def tapekeep_files():
    places = [HOME / ".local", HOME / ".config", HOME / "Library/LaunchAgents", HOME / "Library/Application Support"] + ([pathlib.Path(os.environ["LOCALAPPDATA"]) / "tapekeep", pathlib.Path(os.environ["APPDATA"]) / "tapekeep"] if WINDOWS else [])
    return sorted({str(f) for p in places if p.exists() for f in p.rglob("*") if "tapekeep" in str(f).lower()})


def wrong_window(one):
    # why: people take the line of the other tab, or paste it into the other window
    if args.way == "cmd":
        text = one.run(PS)[1]
        row("confuses", "PowerShell line pasted into cmd", text.splitlines()[1:3])
    how, text, _, _ = one.run(SH, 30)
    if how != "prompt":
        one.type("\x03")
        one.wait_ready(10)
    row("confuses", f"curl line pasted into {args.way}", text.splitlines()[1:4])


def ctrl_c_works(one):
    one.run("ping -n 40 127.0.0.1", 40, until=lambda: "Reply from" in one.text())
    began = time.monotonic()
    one.type("\x03")
    back = one.wait_ready(10)
    row("ok" if back else "look", "control: Ctrl+C in this terminal", f"ends Windows' own ping after {time.monotonic() - began:.1f} s" if back else "does not even end Windows' own ping, so it says nothing about us here")
    if not back:
        subprocess.run(["taskkill", "/F", "/IM", "PING.EXE"], capture_output=True)
        one.wait_ready(10)


def line_of_the_website():
    return SH if args.way == "sh" else PS


def rc_lines():
    return [f"{f.name}: {line.strip()}" for f in sorted(HOME.glob(".*")) if f.is_file() and "history" not in f.name and f.stat().st_size < 100000
            for line in f.read_text(errors="replace").splitlines() if f'export PATH="{HOME}/.local/bin' in line]


def program():
    return pathlib.Path(os.environ["LOCALAPPDATA"]) / "tapekeep/bin/tapekeep.exe" if WINDOWS else HOME / ".local/bin/tapekeep"


def remove_all():
    if program().exists():
        subprocess.run([str(program()), "uninstall", "--purge-data"], env=fresh_env(), cwd=HOME, stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
    for f in HOME.glob(".*"):
        if not WINDOWS and f.is_file() and "history" not in f.name and f.stat().st_size < 100000 and f'export PATH="{HOME}/.local/bin' in f.read_text(errors="replace"):
            f.write_text("".join(line for line in f.read_text().splitlines(True) if f'export PATH="{HOME}/.local/bin' not in line))


def temporary():
    import tempfile
    return sorted(f.name for f in pathlib.Path(tempfile.gettempdir()).glob("tapekeep*"))


def slow(on):
    if args.shop:
        mark = pathlib.Path(args.shop[0]) / "slow"
        mark.touch() if on else mark.unlink(missing_ok=True)


def nobody_there():
    # why: in a script, a container or a CI job there is no terminal to ask in
    command = ["/bin/sh", "-c", SH] if not WINDOWS else [{"cmd": "powershell"}.get(args.way, args.way), "-NoProfile", "-Command", PS]
    began = time.monotonic()
    try:
        extra = {} if WINDOWS else {"start_new_session": True}
        done = subprocess.run(command, env=fresh_env(), cwd=HOME, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120, **extra)
    except subprocess.TimeoutExpired:
        return row("WRONG", "nobody there", "the installer waits for something and never ends")
    text = done.stdout.decode("utf-8", "replace")
    print(f"\n----- nobody there (exit {done.returncode})\n{text}\n-----", flush=True)
    note(done.returncode == 0 and program().exists(), "nobody there", f"installs without a question in {time.monotonic() - began:.0f} s", f"exit {done.returncode}: {text[-300:]}")
    note("\x1b" not in text and "[Y/n]" not in text and "Verified OpenSSH signature" in text, "nobody there: the text", "is plain")
    note(not health() and not rc_lines(), "nobody there: nothing else", "nothing started, no start file touched", f"started: {bool(health())}, lines: {rc_lines()}")
    remove_all()


def ctrl_c_in_the_download(shell=None):
    one, before = Terminal("Ctrl+C in the download", shell), temporary()
    slow(True)
    one.send(line_of_the_website())
    time.sleep(3.5 if args.shop else .7)
    middle = one.text()
    one.type("\x03")
    back = one.wait_ready(15)
    slow(False)
    print(f"\n----- when Ctrl+C came\n{middle}\n----- afterwards\n{one.text()}\n-----", flush=True)
    note(back, "Ctrl+C in the download", "gives the prompt back", "no prompt within 15 s")
    note(not program().exists(), "Ctrl+C in the download: installed", "nothing")
    raw = "".join(one.raw)
    note(raw.rfind("\x1b[?25h") >= raw.rfind("\x1b[?25l"), "Ctrl+C in the download: cursor", "is visible", "stays hidden")
    if not WINDOWS:
        note(not re.search(r"\s-echo\b", one.run("stty -a")[1]), "Ctrl+C in the download: typing", "is shown", "is no longer shown (echo is off)")
    note("typed-after" in one.run("echo typed-after")[1].split("\n", 1)[-1], "Ctrl+C in the download: the window", "works on")
    left = [f for f in temporary() if f not in before]
    note(not left, "Ctrl+C in the download: temporary files", "none left", f"left: {left}", "confuses")
    one.close()
    remove_all()


def says_no(shell=None):
    one = Terminal(f"says no{' in ' + shell if shell else ''}", shell)
    if args.way == "cmd":
        one.run("powershell -NoLogo")
    how, text, took, asked = one.run(
        line_of_the_website(),
        120,
        until=lambda: health() is not None,
        answers={"setup-1": "\x1b", "name": "\x03", "PATH": "n\r", "Start": "n\r"},
    )
    if not asked:
        row("look", "says no", "this installer asks nothing")
    else:
        note(how == "prompt" and not health(), "says no", f"nothing starts, after {asked}")
        note(not rc_lines(), "says no: start files", "untouched", f"{rc_lines()}")
        if not WINDOWS:
            note("tapekeep setup" in text, "says no: next step", "names tapekeep setup", f"{text.splitlines()[-4:]}")
    one.close()
    if not health():
        password_question()
    remove_all()
    return bool(asked)


def one_line_in_cmd():
    # why: a cmd window that started PowerShell keeps its old PATH, so the installer has to say it
    one = Terminal("one line in cmd")
    text = one.run(f'powershell -NoLogo -c "{PS}"', 120, answers={"name": "\x03", "Start": "n\r"})[1]
    knows = re.search(r"tapekeep \d", one.run("tapekeep --version")[1].split("\n", 1)[-1])
    note(knows or "open a new window" in text, "one line in cmd", "says that a new window is needed", f"this window doesn't find tapekeep, and it says: {text.splitlines()[-6:]}", "confuses")
    one.close()
    remove_all()


def password_question():
    one, up = Terminal("password"), "tapekeep up" if WINDOWS else f"{program()} up"
    raw = lambda: "".join(one.raw)
    created = lambda: [f for f in tapekeep_files() if "local-archive" in f and not f.endswith(".lock")]

    def at(kind, seconds=30):
        began = time.monotonic()
        there = wait(lambda: kind_of(one.last_line()) == kind, seconds)
        return time.monotonic() - began if there else None

    def stopped(where):
        one.type("\x03")
        back = one.wait_ready(15)
        note(back, f"Ctrl+C at {where}", "gives the prompt back", f"no prompt within 15 s; last line: {one.last_line()!r}")
        if not back:
            one.type("\r")
            one.wait_ready(5)
        note("typed-after" in one.run("echo typed-after")[1].split("\n", 1)[-1], f"Ctrl+C at {where}: the window", "works on")
        note(not re.search(r"\s-echo\b", one.run("stty -a")[1]) if not WINDOWS else "echo typed-after" in one.text(), f"Ctrl+C at {where}: typing", "is shown", "is no longer shown")
        note("E_INTERNAL" not in one.text(), f"Ctrl+C at {where}: the text", "is plain", "calls it an internal error", "confuses")
        note(not created() and not health(), f"Ctrl+C at {where}: created", "nothing", f"{created()}, answers: {bool(health())}")

    one.send(up)
    took = at("name")
    if not took:
        row("look", "password question", f"up asks for no name; last line: {one.last_line()!r}")
        return one.close()
    row("ok", "question for the name", f"comes after {took:.1f} s: {one.last_line()}")
    stopped("the name")
    one.send(up)
    at("name")
    one.type("\r")
    note(at("password"), "question for the password", f"{one.last_line()}")
    stopped("the password, at once")
    one.send(up)
    at("name")
    one.type("\r")
    at("password")
    time.sleep(3)
    stopped("the password")
    one.send(up)
    at("name")
    one.type("\r")
    at("password")
    time.sleep(3)
    one.type("half a pass\x03echo leak-$((40+2))\recho leak-too\r")
    one.wait_ready(15)
    time.sleep(2)
    note("leak" not in one.text(), "keys typed after Ctrl+C in one go", "do not reach the shell", f"reach it: {one.text()[-200:]!r}")
    one.send(up)
    at("name")
    one.type("\r")
    at("password")
    one.type("short-7\r")
    began = time.monotonic()
    note(wait(lambda: "too short" in one.text(), 20), "a short password", f"is refused, {time.monotonic() - began:.1f} s after Enter")
    at("password")
    one.type("seven\tkites 77\r")
    note(wait(lambda: "One of the keys" in one.text(), 20), "a Tab in the password", "is said, and it asks again")
    at("password")
    one.type("purple giraffX\x7fe 7 kites\r")
    began = time.monotonic()
    if note(at("again"), "a password with a corrected letter", f"is taken, the next question comes {time.monotonic() - began:.1f} s after Enter"):
        time.sleep(3)
        print(f"\n----- the window at the second password\n{hidden(one.text())[-900:]}\n-----", flush=True)
        one.type("another one 77")
        time.sleep(1)
        note(kind_of(one.last_line()) == "again", "keys typed slowly", "leave no trace on the line", f"{one.last_line()!r}")
        one.type("\r")
        note(wait(lambda: bool(re.search(r"not the same|do not match", one.text())), 20), "two different passwords", "are refused, and it asks again")
        at("password")
        time.sleep(3)
        one.type(f"\r{PASSWORD}\r")
        note(wait(health, 60), "a paste with a line break in front", "counts as Enter: it makes a password and starts")
        time.sleep(4)
        note(re.search(r"password\s*:\s*tk-", one.text()), "the made password", "is shown once")
    seen = [word for word in ("short-7", "purple", "giraffe", "kites", "half a pass", "another one") if word in raw()]
    note(not seen, "typed passwords", "never appear in the window", f"are visible: {seen}")
    print(f"\n----- the whole password window\n{hidden(one.text())}\n-----", flush=True)
    one.type("\x03")
    one.wait_ready(15)
    note("giraffe" not in "".join(one.raw), "the rest of that paste", "does not reach the shell after the end either")
    one.close()


def path_for_bash():
    # why: bash on a Mac reads other start files than zsh, so the PATH line can land in the wrong one
    one = Terminal("bash", "bash")
    how, text, took, asked = one.run(SH, 120)
    lines = rc_lines()
    had = not lines
    if had:
        row("look", "bash: the PATH line", "this machine's bash has ~/.local/bin in its PATH already, so nothing was added")
    else:
        note(len(lines) == 1, "bash: the PATH line", f"{lines}")
    two = Terminal("bash, new window", "bash")
    note(re.search(r"tapekeep \d", two.run("tapekeep --version")[1].split("\n", 1)[-1]), "bash: a new window", "finds the program")
    again = one.run(SH, 120)[1]
    note(had or ">> " not in again, "bash: installed twice: the text", "asks for no second PATH line", "tells the person to add the PATH line that is there already", "confuses")
    note(len(rc_lines()) == (0 if had else 1), "bash: installed twice", "still one PATH line", f"{rc_lines()}")
    one.close()
    two.close()
    remove_all()


def update_while_running(one, two):
    import pretend_downloads as get
    folder, archive, repo = (pathlib.Path(a).resolve() for a in args.shop)
    newer = "v" + ".".join(args.now.split(".")[:2] + [str(int(args.now.split(".")[2]) + 1)])
    get.publish(folder, repo, newer, archive)
    row("look", "an update", f"the same programs offered as {newer}")
    how, text, took, asked = one.run(line_of_the_website(), 120)
    if WINDOWS:
        note("in use" in text and "tapekeep down" in text, "update while it records", "says what to do", f"{text.splitlines()[-6:]}")
        two.run("tapekeep down")
        other = two.run(line_of_the_website() if args.way != "cmd" else f'powershell -NoLogo -c "{PS}"', 120)
        text, asked = other[1], other[3]
    old = args.now.removeprefix("v")
    note(re.search(rf"updated\s+from {re.escape(old)} to {re.escape(newer[1:])}", text), "update: text", "names both versions", f"{text.splitlines()[1:9]}")
    note(not asked, "update: questions", "none", f"asks {asked}")
    pid = (health() or {}).get("pid")
    hints = re.findall(r"^\s+((?:launchctl kickstart|systemctl --user restart) .*)$", text, re.M)
    if not WINDOWS and not hints:
        # why: without a service manager the text names `tapekeep down`, and the start is the one that the user knows
        note("tapekeep down" in text, "update: how to restart", "names tapekeep down", f"{text.splitlines()[-6:]}")
        two.run("tapekeep down")
        two.run("tapekeep up", 90)
        note(records(two), "update: the recording after the restart", "goes on")
    for hint in hints:
        code = one.run(f"{hint}; echo code $?")[1]
        if "Failed to connect to bus" in code:
            return row("look", "update: the restart line it prints", "this machine has no session of systemd, so it can't be tried here")
        note("code 0" in code, "update: the restart line it prints", hint, f"{code.splitlines()[-3:]}")
    if not WINDOWS:
        wait(lambda: (health() or {}).get("pid") not in (None, pid), 20)
        note(health() and health().get("pid") != pid, "update: the archive after the restart line", "is a new process and answers", f"before {pid}, now {(health() or {}).get('pid')}")


def purge_while_a_window_is_open(two):
    # why: Windows deletes no file that a running program uses
    two.run("tapekeep up --once", 90)
    up = Terminal("watch stays open")
    up.send("tapekeep watch")
    note(wait(lambda: records(two), 30), "tapekeep watch", "records in its window")
    text = " ".join(two.run("tapekeep uninstall --purge-data")[1].split())
    stuck = [f for f in tapekeep_files() if "client.db" in f]
    note(not stuck or ("could not be deleted" in text and "close its window" in text), "purge while a window is open", "says which file is in use and what to close" if stuck else "deletes everything", f"left {stuck}, and says: {text[-500:]}")
    up.type("\x03")
    up.wait_ready(20)
    up.close()
    # why: the program is gone after the first try, so a second one starts with installing it again
    two.run(line_of_the_website() if args.way != "cmd" else f'powershell -NoLogo -c "{PS}"', 120, answers={"setup-1": "\x1b", "name": "\x03", "Start": "n\r"})
    two.close()
    return Terminal("after installing again")


def records(terminal):
    return re.search(r"Recording +: yes", terminal.run("tapekeep status")[1]) is not None


def finds_it(one, text):
    text2 = one.run("tapekeep --version")[1]
    here = re.search(r"tapekeep \d+\.\d+\.\d+\S*", text2)
    note(here, "same window", f"finds the program: {here and here[0]}", f"does not find tapekeep: {text2.splitlines()[1:3]}", "confuses")
    if here:
        return one
    hints = re.findall(r"^\s+(echo .*|export PATH.*|fish_add_path .*)$", text, re.M)
    for hint in hints:
        one.run(hint)
    if hints:
        again = one.run("tapekeep --version")[1]
        note(re.search(r"tapekeep \d", again), "same window, after the printed hint", "finds the program", f"still not: {again.splitlines()[1:3]}")
        return one
    row("look", "the installer's hint", "names a new window" if re.search(r"new (window|terminal)", text) else "says nothing about a new window")
    one.close()
    return Terminal("first window, opened again")


def journey():
    chats = sample_chats()
    if os.environ.get("FIRST_ONLY"):
        return globals()[os.environ["FIRST_ONLY"]]()
    nobody_there()
    ctrl_c_in_the_download()
    asks = says_no()
    if asks and args.way == "cmd":
        one_line_in_cmd()
    if asks and MACOS:
        path_for_bash()
    one = Terminal("first window")
    if WINDOWS:
        ctrl_c_works(one)
        wrong_window(one)
    if args.way == "cmd":
        one.run("powershell -NoLogo")
    line = line_of_the_website()
    slow(True)
    how, text, took, asked = one.run(line, 180, until=lambda: health() is not None and "setup-1" not in one.kinds)
    slow(False)
    if how == "nothing":
        row("WRONG", "the start through the installer", f"hangs after the last answer: {text.splitlines()[-3:]}")
        one.type(" ")
        how = "until" if wait(lambda: health() is not None, 30) else how
        row("look", "one more key", "lets it go on" if how == "until" else "changes nothing")
    if "password" in one.kinds:
        note("purple" not in "".join(one.raw) and "kites" not in "".join(one.raw), "the chosen password", "is never shown", "is visible in the window")
    good = note(re.search(r"\binstalled\b", text, re.I), "install", f"done after {took:.0f} s{' (6 s of them are the slow line of my server)' if args.shop else ''}", f"failed: {text.splitlines()[-4:-1]}")
    if asked:
        row("look", "install asks", asked)
    if not good:
        return
    by_itself = health() is not None
    if args.way == "cmd" and not by_itself:
        one.run("exit")
    if by_itself:
        row("ok", "install starts Tapekeep", f"after Enter, in the same window; start files: {rc_lines()}")
    else:
        one = finds_it(one, text)
    two = Terminal("second window")
    text2 = two.run("tapekeep --version")[1]
    new = re.search(r"tapekeep \d+\.\d+\.\d+\S*", text2)
    note(new, "new window", f"finds the program: {new and new[0]}", f"does not find tapekeep: {text2.splitlines()[1:3]}")
    if not new:
        return
    if not by_itself:
        audit = two.run("tapekeep audit")[1]
        note(re.search(r"claude-code\s+3", audit), "tapekeep audit", "finds the three sample chats")

        how, demo, took, asked = two.run("tapekeep demo", 60, until=lambda: health() and "Ctrl+C" in two.text().split("tapekeep demo")[-1])
        note(how == "until", "tapekeep demo", f"answers after {took:.1f} s")
        two.type("\x03")
        two.wait_ready(20)
        if not note(wait(lambda: not health(), 10), "stop the demo", "Ctrl+C ends it") and WINDOWS:
            subprocess.run(["taskkill", "/F", "/T", "/IM", "tapekeep.exe"], capture_output=True)
            two.wait_ready(10)


    if by_itself:
        note(one.wait_ready(90), "the first start", "gives the prompt back by itself", f"no prompt within 90 s; last line: {one.last_line()!r}")
    else:
        how, _, took, asked = one.run("tapekeep up", 90)
        note(how == "prompt" and health(), "tapekeep up", f"the prompt is back after {took:.1f} s, and the archive answers")
        if asked:
            row("look", "up asks", asked)
    shown = one.text()
    print(f"\n----- the first window now\n{hidden(shown)[-3500:]}\n-----", flush=True)
    web_page(shown)
    searched = lambda: "mangrove" in two.run("tapekeep search mangrove")[1].split("\n", 1)[-1]
    note(wait(searched, 30), "search", "finds the sample chat")
    two.run("tapekeep search saffron")
    two.run("tapekeep status")

    note("Recording in the background" in shown, "the card", "says that it records in the background")
    if by_itself:
        if args.way == "cmd":
            one.run("exit")
        one = finds_it(one, shown)
    one.close()
    time.sleep(2)
    note(health() and records(two), "the first window is closed", "the archive answers and the recording goes on")
    # why: search shows the title of a chat, so the new word has to find the chat that has it
    chat = sorted(chats.glob("*.jsonl"))[0]
    later = json.loads(chat.read_text(encoding="utf-8").splitlines()[0])
    later |= {"uuid": "later-1", "message": {"role": "user", "content": "And what about zanzibar?"}}
    with open(chat, "a", encoding="utf-8", newline="\n") as log:
        log.write(json.dumps(later) + "\n")
    note(wait(lambda: "mangrove" in two.run("tapekeep search zanzibar")[1].split("\n", 1)[-1], 60), "a new message", "arrives without an open window")
    down = two.run("tapekeep down")
    note(wait(lambda: not health(), 15), "tapekeep down", f"the archive is off ({down[2]:.1f} s)")
    note(not records(two), "tapekeep down: the recording", "is off too")
    one = Terminal("first window, opened again")
    how, text, took, asked = one.run("tapekeep up", 90)
    note(how == "prompt" and health(), "start again", f"the prompt is back after {took:.1f} s, and the archive answers")
    note("mangrove" in two.run("tapekeep search mangrove")[1].split("\n", 1)[-1], "search after the second start", "finds the sample chat")
    stats = two.run("tapekeep stats")[1]
    note(re.search(r"Sessions\s*:\s*3\b", stats), "nothing twice", "three chats after two starts")
    text = two.run("tapekeep uninstall")[1]
    row("ok" if text.count("Removed") >= 2 else "WRONG", "uninstall while it records", text.splitlines()[1:])
    note(wait(lambda: not health(), 10), "uninstall: the archive", "is off")
    kept = tapekeep_files()
    note(not any("watcher.pid" in f for f in kept), "uninstall: the recording", "is off too")
    note(any(f.endswith("local-archive.db") for f in kept), "uninstall keeps the archive", f"{len(kept)} files and folders stay")
    row("look", "who wants the data gone after that", "the program that could do it (--purge-data) is gone; the text names no folder" if str(HOME) not in "\n".join(text.splitlines()[:-1]).split("preserved")[-1] else "the text names the folder")
    if WINDOWS:
        row("look", "PATH after a plain uninstall", "still has our folder" if "tapekeep" in fresh_env()["PATH"].lower() else "is clean")
    one.close()
    one = Terminal("a new window, install again", "powershell" if args.way == "cmd" else None)
    text = one.run(line, 180, answers={"setup-1": "\x1b", "name": "\x03", "Start": "n\r"})[1]
    note(re.search(r"\binstalled\b", text, re.I), "install again over the kept archive", "works", f"failed: {text.splitlines()[-4:-1]}")
    two.close()
    two = Terminal("second window, new")
    if not WINDOWS and not rc_lines():
        for hint in re.findall(r"^\s+(echo .*|export PATH.*|fish_add_path .*)$", text, re.M):
            two.run(hint)
    how, text, took, asked = two.run("tapekeep up", 90)
    note(how == "prompt" and health(), "tapekeep up over the kept archive", f"the archive answers after {took:.1f} s", f"does not run: {text.splitlines()[1:6]}")
    note("mangrove" in two.run("tapekeep search mangrove")[1].split("\n", 1)[-1], "the kept archive after installing again", "still has the sample chat")
    if args.shop:
        update_while_running(one, two)
    if WINDOWS:
        two = purge_while_a_window_is_open(two)
        two.run("tapekeep up", 90)
    text = two.run("tapekeep uninstall --purge-data")[1]
    note(wait(lambda: not health(), 10), "uninstall", "the archive is off")
    left = tapekeep_files()
    files = [f for f in left if not os.path.isdir(f)]
    note(not files, "uninstall leaves nothing", "no file of ours in the home folder", f"left: {files[:8]}")
    if left and not files:
        row("look", "empty folders after uninstall", left)
    three = Terminal("third window")
    gone = three.run("tapekeep --version")[1]
    note(not re.search(r"tapekeep \d", gone), "after uninstall", "a new window doesn't know tapekeep any more")
    if WINDOWS:
        note("tapekeep" not in fresh_env()["PATH"].lower(), "PATH after uninstall", "is clean")
    else:
        still = [f.name for f in HOME.glob(".*") if f.is_file() and "history" not in f.name and f.stat().st_size < 100000 and f'export PATH="{HOME}/.local/bin' in f.read_text(errors="replace")]
        row("ok" if not still else "look", "start files after uninstall", f"our PATH line stays in {still}" if still else "no line of ours")
    note(len(list(chats.glob("*.jsonl"))) == 3, "the user's own chats", "are all still there")
    for terminal in (one, two, three):
        terminal.close()


def shop():
    import pretend_downloads as get
    folder, archive, repo = (pathlib.Path(a).resolve() for a in args.shop)
    version = "v" + re.search(r'(?m)^version = "([^"]+)"$', (repo / "Cargo.toml").read_text(encoding="utf-8"))[1]
    get.offer(folder, repo, [(version, archive)])
    args.now = version[1:]
    port = 443 if WINDOWS else 28443
    if WINDOWS:
        subprocess.run(["certutil", "-addstore", "-f", "Root", str(folder / "ca.crt")], check=True, stdout=subprocess.DEVNULL)
        with open(pathlib.Path(os.environ["SystemRoot"]) / "System32/drivers/etc/hosts", "a") as hosts:
            hosts.write(f"\n127.0.0.1 {get.HOST}\n")
    else:
        with open(HOME / ".curlrc", "x") as f:
            f.write(f'noproxy = "*"\nconnect-to = "::127.0.0.1:{port}"\ncacert = "{folder}/ca.crt"\n')
    server = subprocess.Popen([sys.executable, get.__file__, "serve", str(folder), str(port)])
    if not wait(lambda: not socket.socket().connect_ex(("127.0.0.1", port)), 15):
        sys.exit("STOP: the pretend download server did not start")
    row("look", "download server", f"a pretend one with {version}, not the real one")
    return server


def main():
    if health():
        sys.exit(f"STOP: something already answers on {BASE}")
    server = shop() if args.shop else None
    try:
        journey()
    finally:
        if server:
            server.kill()
        name = {"sh": "Mac" if MACOS else "Linux"}.get(args.way, f"Windows {args.way}")
        import platform
        print(f"\nRESULT {name} {platform.machine()} {platform.release()}")
        for r in rows:
            print("ROW " + json.dumps(r))
        print(f"RESULT: {sum(r['result'] == 'WRONG' for r in rows)} wrong, {sum(r['result'] == 'confuses' for r in rows)} confusing, {len(rows)} looked at", flush=True)
    sys.exit(any(r["result"] == "WRONG" for r in rows))


main()
