import argparse
import fcntl
import os
import pty
import select
import signal
import struct
import sys
import termios
import time

args = argparse.ArgumentParser(description="Runs a command in a terminal of its own, types the answers, and prints what the terminal got.")
args.add_argument("--answers", default="", help="comma-separated, one for each [Y/n]")
args.add_argument("--early", default="", help="typed before the first question")
args.add_argument("--stop-at", default="", help="press Ctrl+C when this text appears")
args.add_argument("--size", default="30x100")
args.add_argument("--resize-at", default="", help="make the window narrower when this text appears")
args.add_argument("command", nargs="+")
args = args.parse_args()

rows, cols = map(int, args.size.split("x"))
answers = args.answers.split(",") if args.answers else []
pid, terminal = pty.fork()
if pid == 0:
    # why: a background test runner can pass an ignored Ctrl+C to the shell
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    time.sleep(0.05)
    os.execvp(args.command[0], args.command)
fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

got = b""
asked = 0
early, stop_at, resize_at = args.early, args.stop_at.encode(), args.resize_at.encode()
end = time.monotonic() + 30
while time.monotonic() < end:
    if select.select([terminal], [], [], 0.1)[0]:
        try:
            chunk = os.read(terminal, 65536)
        except OSError:
            break
        if not chunk:
            break
        got += chunk
    if early and b"\x1b[?25l" in got:
        os.write(terminal, early.encode().decode("unicode_escape").encode())
        early = ""
    if resize_at and resize_at in got:
        fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack("HHHH", rows, 40, 0, 0))
        resize_at = b""
    if stop_at and stop_at in got:
        os.write(terminal, b"\x03")
        stop_at = b""
    if got.count(b"[Y/n]") > asked and asked < len(answers):
        os.write(terminal, answers[asked].encode() + b"\n")
        asked += 1
else:
    os.killpg(pid, signal.SIGKILL)
    got += b"\nTIMED OUT"

try:
    settings = termios.tcgetattr(terminal)
    if not settings[3] & termios.ECHO:
        got += b"\nECHO IS STILL OFF"
except termios.error:
    pass
sys.stdout.buffer.write(got.replace(b"\r\n", b"\n"))
sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) % 256)
