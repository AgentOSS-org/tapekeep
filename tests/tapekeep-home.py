"""Fills a home folder with made-up session logs over 25 weeks, so nobody's own history is in the film."""
import json, os, random, sys, time
from pathlib import Path

home, r, now = Path(sys.argv[1]), random.Random(7), time.time()
for i in range(1284):
    ago = min(r.expovariate(1 / 45), 170) * 86400 + r.random() * 20000
    if time.localtime(now - ago).tm_wday >= 5 and r.random() < .75:
        ago += 2 * 86400
    uid = "%08x-0000-4000-8000-%012x" % (r.getrandbits(32), i)
    path = {"claude": home / ".claude/projects/-home-ada-shop" / (uid + ".jsonl"),
            "codex": home / time.strftime(".codex/sessions/%Y/%m/%d", time.localtime(now - ago)) / ("rollout-2026-" + uid + ".jsonl"),
            "gemini": home / ".gemini/tmp/shop/chats" / ("session-2026-%s.json" % uid)}[r.choices(["claude", "codex", "gemini"], [62, 27, 11])[0]]
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({"type": "user", "sessionId": uid, "cwd": "/home/ada/shop", "timestamp": "2026-12-01T00:00:00Z",
                                "message": {"role": "user", "content": "hi"}}) + "\n")
    os.utime(path, (now - ago, now - ago))
