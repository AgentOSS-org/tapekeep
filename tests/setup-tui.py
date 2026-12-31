#!/usr/bin/env python3
"""Live PTY verification for `tapekeep setup` (alternate screen, keys, masking, cancel, E2E).

Usage:
  python3 -IB tests/setup-tui.py --bins target/debug
"""
import argparse
import codecs
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time


ANSI_TOKEN = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07]*\x07|[^\x1b]+")


class MiniScreen:
    """Zero-dependency terminal screen grid supporting CSI cursor moves and clears."""

    def __init__(self, cols: int, rows: int):
        self.cols, self.rows = cols, rows
        self.grid = [[" "] * cols for _ in range(rows)]
        self.r, self.c = 0, 0

    def feed(self, text: str):
        for tok in ANSI_TOKEN.findall(text):
            if tok.startswith("\x1b["):
                cmd = tok[-1]
                params = tok[2:-1]
                if cmd == "J" and params in ("2", ""):
                    self.grid = [[" "] * self.cols for _ in range(self.rows)]
                elif cmd in ("H", "f"):
                    parts = [int(p) if p.isdigit() else 1 for p in params.split(";")] if params else [1, 1]
                    self.r = max(0, min(self.rows - 1, (parts[0] if len(parts) >= 1 else 1) - 1))
                    self.c = max(0, min(self.cols - 1, (parts[1] if len(parts) >= 2 else 1) - 1))
                elif cmd == "K":
                    for i in range(self.c, self.cols):
                        self.grid[self.r][i] = " "
            elif tok.startswith("\x1b]"):
                continue
            else:
                for ch in tok:
                    if ch == "\r":
                        self.c = 0
                    elif ch == "\n":
                        self.r = min(self.rows - 1, self.r + 1)
                    elif ch >= " ":
                        if 0 <= self.r < self.rows and 0 <= self.c < self.cols:
                            self.grid[self.r][self.c] = ch
                            self.c += 1

    @property
    def display(self):
        return ["".join(row) for row in self.grid]


def fail(msg, screen=None):
    if screen is not None:
        msg += "\n--- screen ---\n" + "\n".join(screen.display)
    raise SystemExit(f"FAIL: {msg}")


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def seed_home(home: Path):
    repo = home / "workspace" / "acme-api"
    (repo / ".git").mkdir(parents=True)
    (repo / ".git" / "config").write_text(
        '[remote "origin"]\n\turl = https://github.com/acme/api.git\n',
        encoding="utf-8",
    )
    claude = home / ".claude" / "projects" / "-home-ada-acme-api"
    claude.mkdir(parents=True)
    extra = home / ".claude-work" / "projects" / "-home-ada-work"
    extra.mkdir(parents=True)
    codex = home / ".codex"
    codex.mkdir(parents=True)
    (codex / "config.toml").write_text('model = "gpt-5"\n', encoding="utf-8")
    cursor = home / ".cursor"
    cursor.mkdir(parents=True)
    (home / ".claude.json").write_text("{}\n", encoding="utf-8")

    secret = "sk-ant-api03-" + "a" * 32
    now = time.time()
    for folder, name, prompt, age_days in [
        (claude, "00000001-0000-4000-8000-000000000001.jsonl", f"Debug mangrove retry ANTHROPIC_API_KEY={secret}", 1),
        (claude, "00000002-0000-4000-8000-000000000002.jsonl", "Add saffron trace waterfall", 26),
        (extra, "00000003-0000-4000-8000-000000000003.jsonl", "Review harbour oauth scopes", 2),
    ]:
        ts = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(now - age_days * 86400))
        sid = name.removesuffix(".jsonl")
        lines = [
            {
                "type": "user",
                "uuid": f"{sid}-u1",
                "parentUuid": None,
                "sessionId": sid,
                "cwd": str(repo),
                "version": "2.1.0",
                "gitBranch": "main",
                "timestamp": ts,
                "message": {"role": "user", "content": prompt},
            },
            {
                "type": "assistant",
                "uuid": f"{sid}-a1",
                "parentUuid": f"{sid}-u1",
                "sessionId": sid,
                "cwd": str(repo),
                "version": "2.1.0",
                "gitBranch": "main",
                "timestamp": ts,
                "requestId": f"req_{sid[:8]}",
                "message": {
                    "id": f"msg_{sid[:8]}",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-5-20250929",
                    "content": [{"type": "text", "text": "Fixed and verified with unit tests."}],
                    "stop_reason": "end_turn",
                    "usage": {
                        "input_tokens": 1200,
                        "output_tokens": 350,
                        "cache_read_input_tokens": 64000,
                        "cache_creation_input_tokens": 0,
                    },
                },
            },
        ]
        path = folder / name
        path.write_text("".join(json.dumps(x) + "\n" for x in lines), encoding="utf-8")
        t = now - age_days * 86400
        os.utime(path, (t, t))


class PtySession:
    def __init__(self, cmd, env, cols=86, rows=20):
        self.cols, self.rows = cols, rows
        self.screen = MiniScreen(cols, rows)
        self.decode = codecs.getincrementaldecoder("utf-8")("replace").decode
        self.raw = bytearray()
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.read(0, 1)
            os.execvpe(cmd[0], cmd, env)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        self.before = termios.tcgetattr(self.fd)
        os.write(self.fd, b"\n")

    def pump(self, timeout=0.05):
        if not select.select([self.fd], [], [], timeout)[0]:
            return True
        try:
            chunk = os.read(self.fd, 65536)
        except OSError:
            return False
        if not chunk:
            return False
        self.raw.extend(chunk)
        self.screen.feed(self.decode(chunk))
        return True

    def visible(self):
        return "\n".join(self.screen.display)

    def wait_for(self, needle, limit=25.0):
        end = time.monotonic() + limit
        while time.monotonic() < end:
            if needle in self.visible():
                return self.visible()
            if not self.pump(0.05):
                break
        fail(f"timed out waiting for {needle!r}", self.screen)

    def send(self, data: bytes, pause=0.06):
        os.write(self.fd, data)
        end = time.monotonic() + pause
        while time.monotonic() < end:
            self.pump(0.02)

    def finish(self, limit=25.0):
        end = time.monotonic() + limit
        while time.monotonic() < end:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid == self.pid:
                while self.pump(0.02):
                    pass
                attrs = termios.tcgetattr(self.fd)
                os.close(self.fd)
                return os.waitstatus_to_exitcode(status), attrs
            self.pump(0.05)
        try:
            os.kill(self.pid, 9)
            os.waitpid(self.pid, 0)
        except OSError:
            pass
        os.close(self.fd)
        fail("child did not exit in time", self.screen)


def base_env(home: Path, bin_dir: Path):
    return {
        "HOME": str(home),
        "USER": "ada",
        "LOGNAME": "ada",
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "PATH": f"{bin_dir}:/usr/bin:/bin",
        "TERM": "xterm-256color",
        "COLORTERM": "truecolor",
        "LANG": "C.UTF-8",
    }


def check_terminal_restored(raw: bytes, before, after):
    if b"\x1b[?1049h" not in raw:
        fail("never entered alternate screen")
    if b"\x1b[?1049l" not in raw:
        fail("never left alternate screen")
    if raw.rfind(b"\x1b[?25h") < raw.rfind(b"\x1b[?25l"):
        fail("cursor remained hidden on exit")
    if raw.rfind(b"\x1b[?7h") < raw.rfind(b"\x1b[?7l"):
        fail("line wrap remained disabled on exit")
    if (after[3] & termios.ECHO) == 0 or (after[3] & termios.ICANON) == 0:
        fail("termios ECHO/ICANON not restored on exit")


def test_cancel_and_masking(tapekeep: Path, tapekeepd: Path):
    with tempfile.TemporaryDirectory(prefix="tk-setup-cancel-") as tmp:
        home = Path(tmp)
        seed_home(home)
        port = free_port()
        env = base_env(home, tapekeep.parent)
        s = PtySession(
            [
                str(tapekeep),
                "setup",
                "--port",
                str(port),
                "--tapekeepd",
                str(tapekeepd),
                "--installed-version",
                "1.1.0",
            ],
            env,
        )
        s.wait_for("Set up · 1 of 2")
        # 20 rapid arrow presses should never shift row 1 header or row 16 footer
        for _ in range(10):
            s.send(b"\x1b[B", 0.02)
        for _ in range(10):
            s.send(b"\x1b[A", 0.02)
        if "tapekeep" not in s.screen.display[0] or "Set up · 1 of 2" not in s.screen.display[0]:
            fail("header drifted after 20 arrow keys", s.screen)
        if "↵ select" not in s.screen.display[15]:
            fail("footer drifted after 20 arrow keys", s.screen)

        # Open Sign-in -> Password -> Choose your own -> type a secret and verify masking
        s.send(b"\x1b[B\x1b[B\r", 0.08)
        s.wait_for("Set up · Sign-in")
        s.send(b"\x1b[B\x1b[B\r", 0.08)
        s.wait_for("Set up · Password")
        s.send(b"\x1b[B\r", 0.08)
        s.wait_for("Enter your dashboard password")
        secret_pw = "velvet-cassette-99"
        s.send(secret_pw.encode(), 0.08)
        if secret_pw in s.visible() or secret_pw.encode() in bytes(s.raw):
            fail("plaintext password appeared on screen or PTY output!", s.screen)
        if "••••••" not in s.visible():
            fail("masked password bullets not shown", s.screen)

        # Cancel with Ctrl+C: must restore terminal, exit cleanly (0), and leave zero config/db files
        s.send(b"\x03", 0.05)
        rc, after = s.finish()
        check_terminal_restored(bytes(s.raw), s.before, after)
        if rc != 0:
            fail(f"expected exit 0 on cancel, got {rc}")
        if (home / ".config/tapekeep/config.toml").exists():
            fail("cancelled setup created config.toml")
        if (home / ".local/state/tapekeep/local-archive.db").exists():
            fail("cancelled setup created local-archive.db")


def test_happy_path_and_mcp(tapekeep: Path, tapekeepd: Path):
    with tempfile.TemporaryDirectory(prefix="tk-setup-e2e-") as tmp:
        home = Path(tmp)
        seed_home(home)
        port = free_port()
        env = base_env(home, tapekeep.parent)
        s = PtySession(
            [
                str(tapekeep),
                "setup",
                "--port",
                str(port),
                "--tapekeepd",
                str(tapekeepd),
                "--once",
                "--no-open",
                "--installed-version",
                "1.1.0",
            ],
            env,
        )
        try:
            s.wait_for("Set up · 1 of 2")
            # Navigate to Capture (row 3: Continue=0, Archive=1, Sign-in=2, Capture=3) and toggle ~/.claude-work
            s.send(b"\x1b[B\x1b[B\x1b[B\r", 0.08)
            s.wait_for("Set up · Capture")
            s.send(b"\x1b[B\x1b[B ", 0.08)  # select ~/.claude-work and press Space
            if "[x]" not in s.visible():
                fail("Space did not check extra Claude folder", s.screen)
            s.send(b"\x1b[A\x1b[A\r", 0.08)  # Done -> back to Review
            s.wait_for("Set up · 1 of 2")
            if "+1 extra Claude folder" not in s.visible():
                fail("Review screen did not reflect +1 extra Claude folder", s.screen)
            # Move back to row 0 (Continue with these settings) and press Enter
            s.send(b"\x1b[A\x1b[A\x1b[A\r", 0.1)
            s.wait_for("Set up · 2 of 2", limit=40.0)
            if "3 sessions" not in s.visible() or "1 secret masked" not in s.visible():
                fail("Step 2 ready headline missing imported sessions/secrets", s.screen)
            # Move up to Claude Code and tick it with Space
            for _ in range(8):
                if "▸ [ ] Claude Code" in s.visible():
                    break
                s.send(b"\x1b[A", 0.05)
            s.send(b" ", 0.08)
            if "Connect 1 client" not in s.visible():
                fail("Checking Claude Code did not update action label", s.screen)
            # Move down to Connect 1 client action and press Enter
            for _ in range(8):
                if "▸ Connect 1 client" in s.visible():
                    break
                s.send(b"\x1b[B", 0.05)
            s.send(b"\r", 0.1)
            rc, after = s.finish(limit=20.0)
            check_terminal_restored(bytes(s.raw), s.before, after)
            if rc != 0:
                fail(f"expected exit 0, got {rc}", s.screen)
            out = bytes(s.raw).decode("utf-8", "replace")
            for want in [
                "Tapekeep is ready (local archive)",
                f"http://127.0.0.1:{port}/sessions",
                "handle   : ada",
                "password : tk-",
                "Connected Claude Code",
            ]:
                if want not in out:
                    fail(f"post-TUI summary missing {want!r}\n--- raw tail ---\n{out[-1500:]}")
            claude_cfg = json.loads((home / ".claude.json").read_text(encoding="utf-8"))
            if "tapekeep" not in claude_cfg.get("mcpServers", {}):
                fail(f"~/.claude.json missing tapekeep MCP entry: {claude_cfg}")
            if "tk_" in json.dumps(claude_cfg):
                fail(f"~/.claude.json leaked a raw token: {claude_cfg}")
        finally:
            subprocess.run(
                [str(tapekeep), "down"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=15,
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bins", required=True, help="Directory with tapekeep and tapekeepd")
    args = parser.parse_args()
    bins = Path(args.bins).resolve()
    tapekeep = bins / "tapekeep"
    tapekeepd = bins / "tapekeepd"
    if not tapekeep.is_file() or not tapekeepd.is_file():
        raise SystemExit(f"missing binaries in {bins}")
    test_cancel_and_masking(tapekeep, tapekeepd)
    print("  ok  cancel + 20 arrow keys + masked password + zero side effects")
    test_happy_path_and_mcp(tapekeep, tapekeepd)
    print("  ok  full setup E2E + extra Claude folder + MCP client connect + clean summary")


if __name__ == "__main__":
    main()
