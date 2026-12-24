#!/usr/bin/env python3
"""Checks that commits and pull requests are written in the one agreed form.

  change-form.py message FILE              a commit message, as git hands it to the commit-msg hook
  change-form.py range BASE..HEAD          every commit that HEAD adds to BASE
  change-form.py pr --title TEXT --body FILE
                                           a pull request; FILE may be - for standard input
  change-form.py self-test                 the checker's own examples

Exit 0: in the form. Exit 1: refused, with the reasons. Exit 2: it could not be checked.
It needs git for commits, no network, and nothing but Python's standard library.
"""
import argparse
import os
import re
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

TYPES = ("feat", "fix", "perf", "docs", "test", "build", "ci", "refactor", "chore")
AREAS = (
    "access", "audit", "auth", "ci", "cli", "deploy", "deps", "docs", "export", "harnesses", "import",
    "install", "mcp", "redact", "release", "schema", "server", "site", "specs", "spool", "store", "tests", "web",
)
PARTS = ("Why:", "What:", "Checked:", "Not checked:")
# why: a pull request may get sections of its own, also as headings such as "## Why"
PULL_REQUEST_PARTS = PARTS
MAY_SAY_NOTHING = ("Not checked:",)
TITLE_MAX = 72
# why: commits from before this moment were written without the rule, and open branches still carry them
RULE_STARTS = datetime(2026, 12, 23, 6, 0, tzinfo=timezone.utc)

EXAMPLE_TEXT = """fix(cli): name the file that could not be read

Why: the command stopped with "not found" and did not say which file it meant.
What: the message now shows the full path.
Checked: a new test with a missing file. It failed before this change.
Not checked: nothing
"""
PULL_REQUEST_EXAMPLE = EXAMPLE_TEXT
EXAMPLE_SIGN_OFF = "\nSigned-off-by: Your Name <you@example.com>\n"

SIGN_OFF = re.compile(r"signed-off-by: \S.* <[^<>\s]+@[^<>\s]+>\s*$", re.I)
TRAILER = re.compile(
    r"(?:[a-z]+(?:-[a-z]+)*-by|fix(?:es|ed)?|close[sd]?|resolve[sd]?|refs?|link|change-id|session): \S"
    r"|(?:fix(?:es|ed)?|close[sd]?|resolve[sd]?|refs?):? (?:[\w.-]+/[\w.-]+)?#\d+\b|\(cherry picked from commit [0-9a-f]+\)$",
    re.I,
)
AI_MAIL = re.compile(
    r"noreply@anthropic\.com|copilot@github\.com|noreply@openai\.com|cursoragent@cursor\.com|aider@aider\.chat|devin-ai-integration"
    r"|\+copilot@users\.noreply\.github\.com",
    re.I,
)
# why: people are called Claude, Devin or Cody too, so a name is a tool's only if no word in it is a person's
AI_PRODUCTS = set("claude anthropic copilot chatgpt gpt codex gemini aider devin windsurf codeium cody deepseek mistral grok qwen llm".split())
AI_PAIRS = ({"google", "ai"}, {"cursor", "agent"})
AI_EXTRAS = set(
    "agent ai assist assistant bot build by chat cli cloud code coder coding context cursor desktop fable fast flash github google haiku large max mini"
    " nano openai opus plus preview pro small sonnet the thinking turbo ultra via vibe with".split()
)
WITH_NAME = re.compile(r"\s*(?:co-authored-by|signed-off-by)\s*:\s*([^<]*)(.*)", re.I)
BY_GIT = re.compile(r"Merge (?:(?:branch|branches|remote-tracking branch|remote-tracking branches|commit|commits|tag|tags) '|pull request #\d)")
FOLDED_LATER = re.compile(r"(?:fixup|squash|amend)! ")
REVERT = re.compile(r'(?:Revert|Reapply) ".+"$')
REVERT_BY_CI = re.compile(r"Revert #\d+: \S")
REVERTED_MERGE = re.compile(r"This reverts merge ([0-9a-f]{7,40})\b")
SCISSORS = re.compile(r"^. -{24} >8 -{24}$", re.M)
NO_ANSWER = re.compile(r"(?:(?:todo|tbd|fixme|n/?a|none|no|nothing)(?:\W+because)?)?\W*$", re.I)
FENCE = re.compile(r" {0,3}(`{3,}|~{3,})(.*)$")


class NotChecked(Exception):
    pass


def git(*args, stdin=None):
    try:
        done = subprocess.run(["git", *args], input=stdin, capture_output=True, check=False)
    except OSError as e:
        raise NotChecked(f"git did not start: {e}") from e
    return done.returncode, done.stdout.decode("utf-8", "replace"), done.stderr.decode("utf-8", "replace").strip()


def is_ai_trailer(line):
    named = WITH_NAME.match(line)
    if not named:
        return False
    if AI_MAIL.search(line):
        return True
    # why: GitHub gives [bot] to apps only, never to a person
    if "[bot]" in named[1].lower() and AI_PRODUCTS & set(re.findall(r"[^\W_]+", named[1].lower())):
        return True
    words = {w for w in re.findall(r"[^\W_]+", named[1].lower()) if not re.match(r"v?\d", w)}
    is_product = bool(words & AI_PRODUCTS) or any(pair <= words for pair in AI_PAIRS)
    return is_product and words <= AI_PRODUCTS | AI_EXTRAS


def ai_faults(body):
    found = next((x for x in without_code(body.split("\n")) if is_ai_trailer(x)), None)
    return [f"an AI tool must not be a co-author or signer: remove the line `{found.strip()}`"] if found else []


def title_faults(title):
    if REVERT.match(title):
        return []
    if FOLDED_LATER.match(title):
        return ["this commit is meant to be folded into another one: do that first with `git rebase -i --autosquash`"]
    faults = []
    if len(title) > TITLE_MAX:
        faults.append(f"the title has {len(title)} characters, {TITLE_MAX} are allowed")
    if title.endswith((".", "\u2026")):
        faults.append("the title must not end with a full stop")
    if title.startswith("Merge "):
        return faults + ["only a merge commit with the title git or GitHub gives it is free: use `git merge --no-edit`"]
    head = re.match(r"([A-Za-z]+)(?:\(([^)]*)\))?(!?):(.*)$", title)
    if not head:
        return faults + ["the title must look like `type(area): what changes`"]
    kind, area, mark, what = head.groups()
    if kind not in TYPES:
        faults.append(f"`{kind}` is not a type. Types: {', '.join(TYPES)}")
    if area is None:
        faults.append(f"the area is missing after `{kind}`. Areas: {', '.join(AREAS)}")
    elif area not in AREAS:
        several = [a for a in re.split(r"[^A-Za-z-]+", area) if a]
        if len(several) > 1:
            faults.append(f"`({area})` must be exactly one area. Areas: {', '.join(AREAS)}")
        else:
            faults.append(f"`{area}` is not an area. Areas: {', '.join(AREAS)}")
    if mark:
        faults.append("no `!` before the colon: say in the text what breaks")
    if not what.strip():
        faults.append("the title does not say what changes")
    elif not re.match(r" \S", what):
        faults.append("exactly one space must follow the colon in the title")
    elif not re.match(r" [a-z]", what):
        faults.append("the text after the colon must begin with a small letter")
    return faults


def without_code(lines):
    shown, fence = [], None
    for line in lines:
        mark = FENCE.match(line)
        if fence:
            if mark and mark[1].startswith(fence) and not mark[2].strip():
                fence = None
            shown.append("")
        elif mark and not (mark[1][0] == "`" and "`" in mark[2]):
            fence = mark[1]
            shown.append("")
        else:
            shown.append(line)
    return shown


def without_hidden_comments(lines):
    shown, hidden = [], False
    for line, outside in zip(lines, without_code(lines)):
        if line != outside and not hidden:
            shown.append(line)
            continue
        kept = ""
        while line:
            if hidden:
                _, end, line = line.partition("-->")
                hidden = not end
            else:
                token = re.search(r"(`+)(?!`).*?(?<!`)\1(?!`)|<!--", line)
                stop = token.end() if token else len(line)
                hidden = bool(token) and token[0] == "<!--"
                kept += line[:token.start() if hidden else stop]
                line = line[stop:]
        shown.append(kept.rstrip())
    return shown


def is_answer(line):
    text = re.sub(r"^\s*(?:[-+*]|\d+[.)])?\s*(?:\[[ xX]\]\s*)?", "", line).strip("*_` \t")
    return bool(re.search(r"[^\W_]", text)) and not NO_ANSWER.match(text)


def part_faults(lines, parts):
    faults, found, before, with_code = [], [], [], set()
    for line, shown in zip(lines, without_code(lines)):
        if found and line != shown:
            with_code.add(found[-1][0])
        line = shown
        name = next((p for p in parts if line.rstrip() == p or (p.endswith(":") and line.startswith(p + " "))), None)
        if name:
            found.append((name, [line[len(name):].strip()]))
        elif found:
            found[-1][1].append(line)
        elif line.strip():
            before.append(line)
    names = [name for name, _ in found]
    for part in parts:
        if part not in names:
            word = re.escape(part.strip("#: "))
            alike = next((x for x in lines if re.match(rf"\W*{word}\b\W*(?::|$)", x, re.I)), None)
            hint = f": `{alike.strip()[:40]}` must be written `{part}` at the start of a line, outside of code" if alike else ""
            faults.append(f"the part `{part}` is missing{hint}")
        elif names.count(part) > 1:
            faults.append(f"the part `{part}` is there {names.count(part)} times")
    if sorted(names) == sorted(parts) and names != list(parts):
        faults.append("the parts are in the wrong order. Right: " + ", ".join(f"`{p}`" for p in parts))
    if found and before:
        reverts = before[0].startswith("This reverts commit")
        faults.append(f"`{before[0].strip()[:40]}` " + (f"belongs into a part, such as `{parts[1]}`" if reverts else "stands before the first part"))
    for name, text in found:
        said = " ".join(" ".join(text).split())
        way_out = f". If nothing is left, write `{name} nothing`" if name in MAY_SAY_NOTHING else ""
        if not re.search(r"[^\W_]", said) and name in with_code:
            faults.append(f"the part `{name}` has only code: add a sentence")
        elif not re.search(r"[^\W_]", said):
            faults.append(f"the part `{name}` is empty{way_out}")
        elif not any(is_answer(x) for x in text) and not (way_out and re.search(r"\bnothing\b", said, re.I)):
            faults.append(f"the part `{name}` says only `{said[:40]}`{way_out or ', with no reason'}")
    return faults


def split_trailers(lines):
    start = len(lines)
    while start and TRAILER.match(lines[start - 1]):
        start -= 1
    return lines[:start], lines[start:]


def trailer_faults(rest, trailers):
    if not any(SIGN_OFF.match(t) for t in trailers):
        if any(SIGN_OFF.match(x) for x in rest):
            return ["`Signed-off-by:` must stand at the very end, only with other trailers"]
        return ["`Signed-off-by: Name <mail>` is missing at the end: commit with `git commit -s`"]
    if rest and rest[-1].strip():
        return [f"an empty line is missing between `{rest[-1].strip()[:60]}` and `{trailers[0][:60]}`"]
    return []


def faults_of(title, body, is_pull_request=False):
    faults = title_faults(title) if title.strip() else ["the title is missing"]
    lines = body.split("\n")
    if is_pull_request:
        lines = [x for x in without_hidden_comments(lines) if not x.startswith("\U0001f916 Generated with")]
    while lines and not lines[-1].strip():
        lines.pop()
    if not is_pull_request:
        if lines and lines[0].strip():
            faults.append("an empty line is missing after the title")
        lines, trailers = split_trailers(lines)
        faults += part_faults(lines, PARTS) + trailer_faults(lines, trailers)
    else:
        faults += part_faults(lines, PULL_REQUEST_PARTS)
    return faults + ai_faults(body)


def split_message(message):
    title, _, body = message.replace("\r\n", "\n").lstrip("\n").partition("\n")
    return title.rstrip(), body


def refuse(what, faults, is_pull_request=False):
    print(f"REFUSED: {what}")
    for fault in faults:
        print(f"  - {fault}")
    print()


def print_example(is_pull_request=False):
    print("An example to copy" + (" (the first line is the title):" if is_pull_request else ":"))
    print()
    print(PULL_REQUEST_EXAMPLE if is_pull_request else EXAMPLE_TEXT + EXAMPLE_SIGN_OFF)


def is_merge_in_progress(title):
    if git("rev-parse", "-q", "--verify", "MERGE_HEAD")[0] == 0:
        return True
    code, last, _ = git("log", "-1", "--format=%P%n%s", "HEAD")
    parents, _, subject = last.partition("\n")
    return code == 0 and len(parents.split()) > 1 and subject.strip() == title


def check_message(path):
    message = SCISSORS.split(read(path))[0]
    code, clean, _ = git("stripspace", "--strip-comments", stdin=message.encode())
    title, body = split_message(clean if code == 0 else message)
    # why: git itself stops a commit with an empty message, and says so better
    if not title and not body.strip():
        return 0
    # why: git needs these commits to exist before it can fold them, so only the range refuses them
    if FOLDED_LATER.match(title) or (BY_GIT.match(title) and is_merge_in_progress(title)):
        faults = ai_faults(body)
    else:
        faults = faults_of(title, body)
    if not faults:
        return 0
    refuse(f"this commit message: {title}", faults)
    print_example()
    return 1


def commits_of(span):
    base, dots, head = span.partition("..")
    if not dots or not base or not head or head.startswith("."):
        raise NotChecked(f"`{span}` is not a range like origin/develop..HEAD")
    for end in (base, head):
        if git("rev-parse", "-q", "--verify", f"{end}^{{commit}}")[0] != 0:
            raise NotChecked(f"git does not know `{end}`, so the commits of this branch cannot be listed. Fetch it first")
    if git("rev-parse", "--is-shallow-repository")[1].strip() == "true":
        raise NotChecked("this is a shallow clone, so commits are missing. Run `git fetch --unshallow` first")
    code, out, err = git("log", "-z", "--reverse", "--format=%H%x00%P%x00%at%x00%ct%x00%B", f"{base}..{head}", "--")
    if code != 0:
        raise NotChecked(f"git log failed: {err}")
    fields = out.split("\0") if out else []
    if len(fields) % 5 == 1 and not fields[-1]:
        fields.pop()
    if len(fields) % 5:
        raise NotChecked("the answer of git log could not be read")
    return [fields[i:i + 5] for i in range(0, len(fields), 5)]


def is_exact_revert(sha, parents, title, body):
    # why: a commit that only undoes the merge it names brings nothing new, so everything in it was signed off once already
    named = REVERTED_MERGE.search(body)
    if not (REVERT_BY_CI.match(title) and named and len(parents.split()) == 1):
        return False
    merge = named[1]
    if git("rev-parse", "-q", "--verify", f"{merge}^2")[0] != 0 or git("merge-base", "--is-ancestor", merge, parents)[0] != 0:
        return False
    # why: these lists name every changed file with its content before and after, so equal lists mean the same change
    changes = [git("diff-tree", "-r", "--no-renames", "--no-abbrev", *pair) for pair in ((merge, f"{merge}^1"), (parents, sha))]
    return changes[0] == changes[1] and changes[0][0] == 0 and bool(changes[0][1].strip())


def judge_commit(parents, authored, committed, message, sha=""):
    title, body = split_message(message)
    # why: a commit counts as old only by both dates, so neither a rebase nor --date alone makes a new one old
    is_old = max(int(authored), int(committed)) < RULE_STARTS.timestamp()
    if len(parents.split()) > 1 and BY_GIT.match(title):
        faults = [] if is_old else ai_faults(body)
        return ("refused" if faults else "merge"), faults
    if is_old:
        return "old", []
    # why: CI undoes a merge that broke develop by itself, and must not sign for a person
    if is_exact_revert(sha, parents, title, body):
        faults = ai_faults(body)
        return ("refused" if faults else "revert"), faults
    faults = faults_of(title, body)
    return ("refused" if faults else "ok"), faults


def check_range(span):
    count = {"ok": 0, "merge": 0, "revert": 0, "old": 0, "refused": 0}
    for sha, parents, authored, committed, message in commits_of(span):
        verdict, faults = judge_commit(parents, authored, committed, message, sha)
        count[verdict] += 1
        if faults:
            refuse(f"commit {sha[:12]}: {split_message(message)[0]}", faults)
    if count["refused"]:
        print_example()
        print("To repair the last commit: git commit --amend -s")
        print(f"To repair an older one:    git rebase -i {span.partition('..')[0]}, and mark it with `reword`")
        print()
    print(
        f"change-form: {sum(count.values())} commit(s) in {span}: {count['ok']} in the form, {count['refused']} refused, "
        f"{count['merge']} merge(s) by git, {count['revert']} exact revert(s) by CI, {count['old']} from before {RULE_STARTS:%Y-%m-%d %H:%M} UTC"
    )
    return 1 if count["refused"] else 0


def check_pull_request(title, body):
    faults = faults_of(title, re.sub(r"\r\n?", "\n", body), is_pull_request=True)
    if "\n" in title.strip():
        faults.insert(0, "the title must be one line")
    if not faults:
        print("change-form: the pull request is in the form")
        return 0
    refuse(f"this pull request: {title}", faults, is_pull_request=True)
    print_example(is_pull_request=True)
    return 1


def read(path):
    try:
        if path == "-":
            return sys.stdin.buffer.read().decode("utf-8", "replace")
        with open(path, "rb") as f:
            return f.read().decode("utf-8", "replace")
    except OSError as e:
        raise NotChecked(f"{path} could not be read: {e.strerror}") from e


def revert_faults():
    failed, home = [], os.getcwd()

    def do(*args, stdin=None):
        code, out, err = git("-c", "user.name=T", "-c", "user.email=t@example.com", *args, stdin=stdin)
        if code != 0:
            raise NotChecked(f"git {' '.join(args[:2])} failed in the self-test: {err}")
        return out.strip()

    def commit(files, message, *parents):
        do("read-tree", "--empty")
        for name, text in files.items():
            blob = do("hash-object", "-w", "--stdin", stdin=text.encode())
            do("update-index", "--add", "--cacheinfo", f"100644,{blob},{name}")
        return do("commit-tree", do("write-tree"), *(x for p in parents for x in ("-p", p)), "-m", message)

    with tempfile.TemporaryDirectory() as folder:
        try:
            os.chdir(folder)
            do("init", "-q")
            first = commit({"a": "one"}, "first")
            merge = commit({"a": "two"}, "Merge pull request #7 from side", first, commit({"a": "two"}, "side", first))
            before = commit({"a": "two", "b": "later"}, "later", merge)
            title, names_it = "Revert #7: a gate went red", f"This reverts merge {merge[:12]} (#7)."
            undone, now = {"a": "one", "b": "later"}, str(int(RULE_STARTS.timestamp()))
            for name, files, message, expected in (
                ("an exact revert", undone, f"{title}\n\n{names_it}", "revert"),
                ("a revert with something added", undone | {"b": "more"}, f"{title}\n\n{names_it}", "refused"),
                ("a revert of only a part", {"a": "half", "b": "later"}, f"{title}\n\n{names_it}", "refused"),
                ("a revert that names no merge", undone, title, "refused"),
                ("a revert that names an ordinary commit", undone, f"{title}\n\nThis reverts merge {before[:12]}.", "refused"),
                ("a revert with a title of its own", undone, f"undo it\n\n{names_it}", "refused"),
            ):
                got = judge_commit(before, now, now, message, commit(files, message, before))[0]
                if got != expected:
                    failed.append(f"{name}: expected {expected}, got {got}")
        finally:
            os.chdir(home)
    return failed


def self_test():
    good = EXAMPLE_TEXT + EXAMPLE_SIGN_OFF
    title, rest = good.split("\n", 1)
    parts = "Why: a reason\nWhat: a change\nChecked: a test\nNot checked: nothing\n"
    right = {
        "the example": good,
        "a title of 72 characters": "fix(cli): " + "a" * 62 + "\n" + rest,
        "a list inside a part": good.replace("What: the", "What:\n- one\n- two: the"),
        "empty lines between the parts": good.replace("\nWhat:", "\n\nWhat:").replace("\nNot checked:", "\n\nNot checked:"),
        "None with a reason": f"{title}\n\n{parts}{EXAMPLE_SIGN_OFF}".replace("a test", "None, because it changes only a comment"),
        "a part name inside a code block": good.replace("Not checked:", "```\nWhy: from the log\n```\nNot checked:"),
        "a revert": f'Revert "{"x" * 90}."\n{rest}',
        "a person as co-author": good + "Co-authored-by: Ada Example <ada@example.com>\n",
        **{
            f"no AI tool: {who}": good.replace("Your Name <you@example.com>", f"{who}\nCo-authored-by: {who}")
            for who in ("Claude Martin <claude.martin@example.com>", "Devin Smith <d@example.com>", "Cody Ray Fox <c@example.com>", "Ada Example <ada@" "mistral.ai>", "dependabot[bot] <a@example.com>")
        },
        "Fixes without a colon": good.replace("Signed-off", "Fixes #12\nCloses owner/repo#7\nLink: https://example.com\nSigned-off"),
        "an AI line as an example in a code block": good.replace("Not checked:", "```\nCo-authored-by: Claude <noreply@anthropic.com>\n```\nNot checked:"),
        "Windows line ends": good.replace("\n", "\r\n"),
    }
    wrong = {
        "no form at all": ("Stop the crash\n", "type(area)"),
        "an unknown type": (good.replace("fix(", "wip("), "is not a type"),
        "an unknown area": (good.replace("(cli)", "(kitchen)"), "is not an area"),
        "two areas": (good.replace("(cli)", "(cli,web)"), "exactly one area"),
        "no area": (good.replace("(cli)", ""), "area is missing"),
        "a capital letter": (good.replace(": name", ": Name"), "small letter"),
        "a full stop": (good.replace(title, title + "."), "full stop"),
        "73 characters": ("fix(cli): " + "a" * 63 + "\n" + rest, "73 characters"),
        "two spaces": (good.replace("): name", "):  name"), "one space"),
        "no empty line after the title": (good.replace("\n\nWhy", "\nWhy"), "after the title"),
        "a missing part": (good.replace("Checked: a new", "a new"), "`Checked:` is missing"),
        "an empty part": (f"{title}\n\n{parts}{EXAMPLE_SIGN_OFF}".replace("a change", ""), "`What:` is empty"),
        "an empty last part": (good.replace("Not checked: nothing", "Not checked:"), "`Not checked:` is empty"),
        "only a dash": (f"{title}\n\n{parts}{EXAMPLE_SIGN_OFF}".replace("a test", "-"), "`Checked:` is empty"),
        "only code": (f"{title}\n\n{parts}{EXAMPLE_SIGN_OFF}".replace("a test", "\n```\nrun it\n```"), "`Checked:` has only code"),
        "a part inside a code block": (good.replace("Checked: a", "```\nChecked: b\n```\na"), "outside of code"),
        "None in a list": (f"{title}\n\n{parts}{EXAMPLE_SIGN_OFF}".replace("a test", "\n- **N/A**\n- [ ] TODO"), "says only"),
        "a reason that is not there": (f"{title}\n\n{parts}{EXAMPLE_SIGN_OFF}".replace("a test", "None, because ..."), "says only"),
        "a stand-in": (f"{title}\n\n{parts}{EXAMPLE_SIGN_OFF}".replace("a reason", "TODO"), "says only"),
        "the wrong order": (f"{title}\n\nWhat: a\nWhy: b\nChecked: c\nNot checked: d\n{EXAMPLE_SIGN_OFF}", "wrong order"),
        "a part twice": (good.replace("Checked: a", "Why: again\nChecked: a"), "2 times"),
        "text before the parts": (good.replace("\nWhy:", "\nHello\n\nWhy:"), "before the first part"),
        "bold part names": (good.replace("Why:", "**Why:**"), "must be written `Why:`"),
        "no sign-off": (EXAMPLE_TEXT, "git commit -s"),
        "a sign-off without a mail address": (good.replace(" <you@example.com>", ""), "Signed-off-by"),
        "no empty line before the trailers": (good.replace("nothing\n\n", "nothing\n"), "between `Not checked: nothing` and `Signed-off-by"),
        "an unknown line above the trailers": (good.replace("Signed-off", "macOS: open\nSigned-off"), "between `macOS: open` and"),
        **{
            f"the AI tool {who}": (f"{good}Co-authored-by: {who}\n", "AI tool")
            for who in (
                "Claude <noreply@anthropic.com>", "Someone <noreply@anthropic.com>", "Claude Opus 5.6 (1M context) <a@example.com>",
                "GitHub Copilot <a@example.com>", "gpt-5 <a@example.com>", "Cursor Agent <a@example.com>", "Google AI <a@example.com>",
                "aider (claude-opus-5) <a@example.com>", "devin-ai-integration[bot] <a@example.com>", "Claude",
                "copilot-swe-agent[bot] <1+Copilot@" "users.noreply.github.com>", "Somebody <1+Copilot@" "users.noreply.github.com>",
                "chatgpt-codex-connector[bot] <a@example.com>", "Gemini Code Assist <a@example.com>",
            )
        },
        "a revert without parts": ('Revert "x"\n\nThis reverts commit 1234567.\n' + EXAMPLE_SIGN_OFF, "`Why:` is missing"),
        "a merge title on an ordinary commit": ("Merge branch 'x'\n", "only a merge commit"),
    }
    failed = []
    for name, message in right.items():
        faults = faults_of(*split_message(message))
        if faults:
            failed.append(f"{name}: refused with {faults}")
    for name, (message, reason) in wrong.items():
        faults = faults_of(*split_message(message))
        if not any(reason in f for f in faults):
            failed.append(f"{name}: expected `{reason}`, got {faults}")
    new, old = str(int(RULE_STARTS.timestamp())), str(int(RULE_STARTS.timestamp()) - 1)
    for name, commit, expected in (
        ("a merge by git", ("a b", new, new, "Merge branch 'x' into y"), "merge"),
        ("a merge by GitHub", ("a b", new, new, "Merge pull request #12 from a/b"), "merge"),
        ("a merge with a title of its own", ("a b", new, new, "Merge develop with the new gate"), "refused"),
        ("a merge title with one parent", ("a", new, new, "Merge branch 'x' into y"), "refused"),
        ("a merge with an AI co-author", ("a b", new, new, "Merge branch 'x' into y\n\nCo-authored-by: Claude <noreply@anthropic.com>"), "refused"),
        ("a commit to be folded", ("a", new, new, "fixup! " + title), "refused"),
        ("an old commit", ("a", old, old, "wip"), "old"),
        ("a new commit with an old author date", ("a", old, new, "wip"), "refused"),
        ("a new commit in the form", ("a", new, new, good), "ok"),
    ):
        got = judge_commit(*commit)[0]
        if got != expected:
            failed.append(f"{name}: expected {expected}, got {got}")
    failed += revert_faults()
    text = "\n\n".join(f"{p} an answer" for p in PULL_REQUEST_PARTS)
    last = f"{PULL_REQUEST_PARTS[-1]} an answer"
    for name, body, reason in (
        ("the example", PULL_REQUEST_EXAMPLE.partition("\n")[2], None),
        ("without a sign-off, with a footer", text + "\n\n\U0001f916 Generated with a tool\n", None),
        ("a comment sign inside inline code", text + " about `<!--` in a page", None),
        ("an answer only in a hidden comment", text.replace(last, last.replace("an answer", "<!-- an\nanswer -->")), "is empty"),
        ("a part only in a hidden comment", text.replace(last, f"<!--\n{last}\n-->"), "is missing"),
        ("no text", "", "is missing"),
    ):
        faults = faults_of(title, body, is_pull_request=True)
        if (faults and not reason) or (reason and not any(reason in f for f in faults)):
            failed.append(f"a pull request, {name}: expected {reason}, got {faults}")
    guide = Path(__file__).resolve().parent.parent / "CONTRIBUTING.md"
    if guide.exists():
        text = guide.read_text(encoding="utf-8")
        for name, wanted in (("types", ", ".join(TYPES) + "."), ("areas", ", ".join(AREAS) + "."), ("example", good)):
            if wanted.strip() not in text:
                failed.append(f"CONTRIBUTING.md shows other {name} than this checker accepts")
    for line in failed:
        print(f"FAIL: {line}")
    print(f"change-form self-test: {len(failed)} fault(s) in {len(right) + len(wrong)} messages, 9 commits, 6 reverts and 6 pull requests")
    return 1 if failed else 0


def main():
    for stream in (sys.stdout, sys.stderr):
        stream.reconfigure(errors="replace")
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True, metavar="message | range | pr | self-test")
    commands.add_parser("message").add_argument("file")
    commands.add_parser("range").add_argument("span", metavar="BASE..HEAD")
    pull_request = commands.add_parser("pr")
    pull_request.add_argument("--title", required=True)
    pull_request.add_argument("--body", required=True, metavar="FILE")
    commands.add_parser("self-test")
    args = parser.parse_args()
    try:
        if args.command == "message":
            return check_message(args.file)
        if args.command == "range":
            return check_range(args.span)
        if args.command == "pr":
            return check_pull_request(args.title, read(args.body))
        return self_test()
    except NotChecked as e:
        print(f"NOT CHECKED: {e}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
