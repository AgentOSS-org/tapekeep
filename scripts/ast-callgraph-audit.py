#!/usr/bin/env python3
"""Zero-daemon Rust AST/call-graph security auditor using SQLite recursive CTEs.

Indexes functions, directed caller->callee edges, HTTP routes, sinks, and
validators into SQLite (in-memory or --db), then traces every unguarded sink
back to HTTP entrypoints so security audits can drive UNEXPLAINED to 0.
"""
import argparse
import json
import re
import sqlite3
import sys
from pathlib import Path

FN_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?:<[^>]*>)?\s*\(([^)]*)\)",
    re.MULTILINE,
)
ROUTE_RE = re.compile(
    r'\.route\(\s*"([^"]+)"\s*,\s*(?:axum::routing::)?(get|post|put|patch|delete|any)\(\s*([A-Za-z0-9_:]+)\s*\)'
)
CALL_RE = re.compile(r"(?:[A-Za-z0-9_]+::|\.)?([A-Za-z_][A-Za-z0-9_]*)\s*\(")
KEYWORDS = {
    "if", "for", "while", "match", "return", "Some", "None", "Ok", "Err",
    "vec", "format", "println", "eprintln", "write", "writeln", "assert",
    "assert_eq", "assert_ne", "debug_assert", "matches", "include", "concat",
    "env", "cfg", "derive", "allow", "expect", "unwrap", "clone", "into",
    "from", "as_str", "to_string", "to_owned", "len", "is_empty", "iter",
    "map", "filter", "collect", "push", "insert", "get", "unwrap_or",
    "unwrap_or_else", "ok_or", "ok_or_else", "map_err", "and_then",
    "new", "default", "run", "open", "close", "drop", "fmt",
}

SINKS = {
    "fs_path_join": re.compile(r"\.join\s*\("),
    "fs_write": re.compile(r"\b(?:fs::write|OpenOptions|File::create|create_dir_all)\b"),
    "fs_delete": re.compile(r"\b(?:fs::remove_file|fs::remove_dir|fs::remove_dir_all)\b"),
    "fs_read": re.compile(r"\b(?:fs::read|fs::read_to_string|File::open)\b"),
    "process": re.compile(r"\b(?:Command::new|process::Command)\b"),
    "net_egress": re.compile(r"\b(?:reqwest|TcpStream::connect|Client::new|ClientBuilder)\b"),
    "unsafe": re.compile(r"\bunsafe\s*\{"),
}
VALIDATORS = {
    "containment": re.compile(r"\b(?:canonicalize|starts_with|openat|O_NOFOLLOW|cap_std)\b"),
    "auth": re.compile(r"\b(?:authenticate|authorize|require_admin|is_admin|Principal|verify_token)\b"),
    "explicit_validate": re.compile(r"\b(?:validate_|safe_rel_path|check_name|sanitize|allowlist)\b"),
    "bounds": re.compile(r"\b(?:MAX_|checked_|saturating_|limit|clamp)\b"),
}


def strip_comments(src: str) -> str:
    src = re.sub(r"/\*.*?\*/", lambda m: "\n" * m.group(0).count("\n"), src, flags=re.S)
    return re.sub(r"//[^\n]*", "", src)


def find_block_end(src: str, open_brace: int) -> int:
    depth = 0
    in_str = False
    esc = False
    i = open_brace
    n = len(src)
    while i < n:
        ch = src[i]
        if in_str:
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == '"':
                in_str = False
        else:
            if ch == '"':
                in_str = True
            elif ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    return i + 1
        i += 1
    return n


def extract_file(path: Path, root: Path):
    raw = path.read_text(encoding="utf-8", errors="replace")
    clean = strip_comments(raw)
    rel = path.relative_to(root).as_posix()
    test_mod = re.search(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]", clean)
    test_offset = test_mod.start() if test_mod else len(clean)

    routes = []
    for rm in ROUTE_RE.finditer(clean[:test_offset]):
        line = clean.count("\n", 0, rm.start()) + 1
        routes.append((rm.group(2).upper(), rm.group(1), rm.group(3), rel, line))

    fns = []
    calls = []
    for fm in FN_RE.finditer(clean):
        if fm.start() >= test_offset:
            continue
        prefix = clean[max(0, fm.start() - 120):fm.start()]
        if re.search(r"#\[\s*(?:tokio::)?test\b", prefix):
            continue
        brace = clean.find("{", fm.end())
        semi = clean.find(";", fm.end())
        if brace == -1 or (semi != -1 and semi < brace):
            continue
        end = find_block_end(clean, brace)
        body = clean[brace:end]
        fn_name = fm.group(1)
        params = fm.group(2)
        line_start = clean.count("\n", 0, fm.start()) + 1
        sinks = sorted(k for k, rx in SINKS.items() if rx.search(body))
        validators = sorted(k for k, rx in VALIDATORS.items() if rx.search(body))
        path_join_param = 0
        if "fs_path_join" in sinks:
            pnames = set(re.findall(r"\b([a-z_][a-z0-9_]*)\s*:", params))
            for jm in re.finditer(r"\.join\s*\(([^)]{1,120})\)", body):
                arg = jm.group(1)
                if any(re.search(rf"\b{re.escape(p)}\b", arg) for p in pnames) or "format!" in arg:
                    path_join_param = 1
                    break
        fns.append((rel, fn_name, line_start, path_join_param, ",".join(sinks), ",".join(validators)))
        seen_edges = set()
        for cm in CALL_RE.finditer(body):
            callee = cm.group(1)
            if callee in KEYWORDS or callee == fn_name:
                continue
            key = (fn_name, callee)
            if key not in seen_edges:
                seen_edges.add(key)
                cline = line_start + body.count("\n", 0, cm.start())
                calls.append((fn_name, callee, rel, cline))
    return fns, calls, routes


def build_db(root: Path, db_path: str) -> sqlite3.Connection:
    con = sqlite3.connect(db_path)
    con.executescript("""
        DROP TABLE IF EXISTS fns;
        DROP TABLE IF EXISTS calls;
        DROP TABLE IF EXISTS routes;
        CREATE TABLE fns (
            file TEXT, fn_name TEXT, line_start INT,
            path_join_param INT, sinks TEXT, validators TEXT
        );
        CREATE TABLE calls (caller TEXT, callee TEXT, file TEXT, line INT);
        CREATE TABLE routes (method TEXT, path TEXT, handler TEXT, file TEXT, line INT);
    """)
    scan_roots = [root / "crates"] if (root / "crates").is_dir() else [root]
    rs_files = []
    for base in scan_roots:
        for p in sorted(base.rglob("*.rs")):
            parts = set(p.parts)
            if parts & {"target", "node_modules", ".git", "tests", "benches", "examples"}:
                continue
            if p.name == "build.rs":
                continue
            rs_files.append(p)
    for p in rs_files:
        fns, calls, routes = extract_file(p, root)
        con.executemany("INSERT INTO fns VALUES (?,?,?,?,?,?)", fns)
        con.executemany("INSERT INTO calls VALUES (?,?,?,?)", calls)
        con.executemany("INSERT INTO routes VALUES (?,?,?,?,?)", routes)
    con.executescript("""
        CREATE INDEX idx_calls_callee ON calls(callee);
        CREATE INDEX idx_routes_handler ON routes(handler);
    """)
    con.commit()
    return con


def trace_to_routes(con: sqlite3.Connection, fn_name: str, max_depth: int = 6):
    return con.execute(
        """
        WITH RECURSIVE trace(fn, depth, chain) AS (
            SELECT ?, 0, ?
            UNION ALL
            SELECT c.caller, t.depth + 1, c.caller || ' -> ' || t.chain
            FROM trace t
            JOIN calls c ON c.callee = t.fn
            WHERE t.depth < ? AND instr(' ' || t.chain || ' ', ' ' || c.caller || ' ') = 0
        )
        SELECT DISTINCT r.method, r.path, t.depth, t.chain
        FROM trace t
        JOIN routes r ON r.handler = t.fn OR r.handler LIKE '%::' || t.fn
        ORDER BY t.depth, r.path
        LIMIT 25
        """,
        (fn_name, fn_name, max_depth),
    ).fetchall()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("repo", type=Path, help="Path to Rust repository root")
    ap.add_argument("--db", default=":memory:", help="Optional SQLite output path")
    ap.add_argument("--trace", help="Trace a specific function back to HTTP routes")
    ap.add_argument("--json", action="store_true", help="Emit structured JSON report")
    args = ap.parse_args()

    root = args.repo.resolve()
    if not root.is_dir():
        sys.exit(f"error: not a directory: {root}")
    con = build_db(root, args.db)

    fn_count = con.execute("SELECT COUNT(*) FROM fns").fetchone()[0]
    edge_count = con.execute("SELECT COUNT(*) FROM calls").fetchone()[0]
    route_count = con.execute("SELECT COUNT(*) FROM routes").fetchone()[0]

    if args.trace:
        traces = trace_to_routes(con, args.trace)
        if args.json:
            print(json.dumps({"target": args.trace, "traces": traces}, indent=2))
        else:
            print(f"Trace for {args.trace}: {len(traces)} route path(s)")
            for method, path, depth, chain in traces:
                print(f"  [{method} {path}] (depth {depth}): {chain}")
        return 0

    candidates = []
    for file, fn_name, line_start, pj, sinks, validators in con.execute(
        "SELECT file, fn_name, line_start, path_join_param, sinks, validators FROM fns ORDER BY file, line_start"
    ):
        sink_set = set(s for s in sinks.split(",") if s)
        val_set = set(v for v in validators.split(",") if v)
        reasons = []
        if pj and "containment" not in val_set:
            reasons.append("unguarded_path_join")
        if "process" in sink_set:
            reasons.append("process_exec")
        if "unsafe" in sink_set:
            reasons.append("unsafe_block")
        if "net_egress" in sink_set and "explicit_validate" not in val_set:
            reasons.append("net_egress")
        if reasons:
            traces = trace_to_routes(con, fn_name)
            candidates.append({
                "file": file,
                "line": line_start,
                "fn": fn_name,
                "reasons": reasons,
                "sinks": sorted(sink_set),
                "validators": sorted(val_set),
                "reachable_routes": [
                    {"method": m, "path": p, "depth": d, "chain": c} for m, p, d, c in traces
                ],
            })

    report = {
        "repo": str(root),
        "functions": fn_count,
        "call_edges": edge_count,
        "routes": route_count,
        "candidates": candidates,
        "unexplained_count": len(candidates),
    }
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(f"AST-AUDIT {root.name}: {fn_count} fns, {edge_count} call edges, {route_count} routes")
        print(f"UNEXPLAINED: {len(candidates)} candidate sink(s) requiring verification")
        for c in candidates:
            tag = ",".join(c["reasons"])
            print(f"  - {c['file']}:{c['line']} {c['fn']} [{tag}] validators={c['validators']}")
            for tr in c["reachable_routes"][:3]:
                print(f"      route {tr['method']} {tr['path']} (depth {tr['depth']}): {tr['chain']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
