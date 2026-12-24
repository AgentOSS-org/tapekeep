# Tapekeep v0.1 Architecture Summary

This repository implements an automatic trace collector for AI coding harnesses and a shared archive for the traces.

## Product & Engineering Decisions

1. **Name, Binaries & Ports:** **`Tapekeep`**: two Rust binaries:
   - `tapekeep`: thin local collector, redactor, bounded disk spooler, and query/export CLI (zero server or archive-DB dependencies).
   - `tapekeepd`: shared archive daemon, embedded VPC console, and optional 5-tool read-only MCP server (default `127.0.0.1:7620`, `./deploy-app.sh`). 100% zero-telemetry.
2. **v0.1 Harness Adapters:** 6 Tier-1 passive adapters (**Claude Code**, **Codex CLI**, **Cursor**, **OpenCode**, **Gemini CLI**, **Antigravity**) + **Generic OTLP/JSONL** receiver. Cursor & OpenCode use change-triggered, non-blocking micro-batch `SQLITE_OPEN_READONLY` reads (<15 ms tx, `LIMIT 128`, `VACUUM` rowid recovery). Windsurf encrypted `.pb` is reported honestly as unsupported passively. Cline/Roo, Aider, and Pi follow in v0.2.
3. **v0.1 Storage Backends:** Both **SQLite WAL** (solo/small team default + FTS5) and **PostgreSQL 16+** (company VPC scale + monthly partitions + `GIN(tsvector)`) behind one `ArchiveStore` seam, storing **dual-fidelity `raw_zstd` verbatim post-redaction JSON + normalized relational tables** (`sessions`, `events`, `tool_calls`, `usage_tokens`, `files_touched`, `ingest_batches`, `audit_log`). ClickHouse + S3/Iceberg cold lakehouse sink deferred to v0.2.
4. **Local Capture Privacy Policy:** Explicit opt-in on `tapekeep init` (`discover` lists detected harnesses/repos; user chooses allowlist or passes `--all-repos`; `.traceignore` always respected, with the rules of a `.gitignore`, in the chat's folder and every folder above it, and in doubt more is left out; with an allowlist, only what a session does in allowed repos is saved, and saving ends when it enters another repo). Fail-closed two-pass linear-time client redactor with keyed BLAKE3 placeholders (`[REDACTED:rule:tag8]`), mandatory `redaction_proof`, and `openat(O_NOFOLLOW | O_NONBLOCK)` + `S_ISREG` + `nlink == 1` + hookless `.git/config` parsing.
5. **Default Shared VPC Visibility:** `team` for git repos matching configured org/repo patterns; `private` for unmatched local directories (overridable per repo/session). Enforced in `ArchiveStore` alongside transaction-bound token revocation checks and VPC `handle + password` auth (off-async Argon2id, rate limits/lockouts, HttpOnly cookies, SSH `reset-password`).

## Workspace Crates

| Crate | Role |
|---|---|
| `crates/tapekeep-schema` | Wire v1 DTOs, deterministic `session_uid`/`event_uid`/idempotency keys, `raw_zstd` codec (zero I/O) |
| `crates/tapekeep-redact` | Fail-closed two-pass linear-time `RegexSet` redactor, keyed BLAKE3 placeholders, `RedactionProof` |
| `crates/tapekeep-harnesses` | `HarnessAdapter` seam: JSONL tailer, micro-batch SQLite reader, JSON snapshot-differ, OTLP receiver, hookless `.git/config` parser |
| `crates/tapekeep-spool` | Upload queue in SQLite: an upload and its read position are saved in one transaction, one process collects at a time (file lock), uploads of at most 4 MiB, 512 MiB cap |
| `crates/tapekeep-store` | `ArchiveStore` seam (`SqliteStore` + `PostgresStore`), dual-fidelity schema, FTS5/`tsvector`, transaction-bound revocation, append-only `audit_log` |
| `crates/tapekeep-auth` | VPC `handle + password` (off-async Argon2id, rate limits/lockouts, HttpOnly cookies, SSH `reset-password`), scoped tokens, HMAC-bound `Mcp-Session-Id` |
| `crates/tapekeep-export` | Streaming JSONL, Arrow/Parquet, OpenAI/Anthropic chat, open `eval-cases` JSONL, lossless `raw-bundle` |
| `crates/tapekeep-mcp` | Optional read-only 5-tool MCP surface with token budgets + random 128-bit nonce untrusted-data framing |
| `crates/tapekeep-cli` | `tapekeep` thin collector & query CLI (fail-closed TLS 1.3 off loopback; zero server deps) |
| `crates/tapekeep-server` | `tapekeepd` daemon: Axum ingest/read/export API, embedded VPC console, optional `/mcp`, `/healthz` |

## Formal Verification (`specs/`)

1. `specs/spool/SpoolCheckpointDedup.tla`: Crash-safe tail/checkpoint + bounded disk spool + network replay → server idempotent dedup.
2. `specs/auth/TokenRevocationRace.tla`: Middleware admission vs. DB-tx commit revocation race + client spool preservation on `401/403`.
3. `specs/redact/RedactionFailClosedGate.tla`: Broken custom policy reload halts capture; server rejects batches lacking valid `redaction_proof`.

## Performance Budgets

- Stripped `tapekeep` release CLI binary: `<= 12 MB` (measured `10.4 MB`).
- CLI `--help` cold median latency: `<= 25 ms` (measured `4.6 ms`).
- Fresh offline quickstart TTFV (`audit` + `up --once` + `/readyz`): `<= 15 s` (measured `0.47 s`).
- Concurrent 8-thread HTTP + MCP soak: `0` FD leaks, bounded RSS growth, `< 1 s` graceful `SIGTERM` drain.

## Security & Threat Model

- **Client-side secret exfiltration prevention:** Deterministic two-pass Rust `RegexSet` redactor + keyed BLAKE3 placeholders run locally before spooling or upload; invalid policy fails closed.
- **Symlink / TOCTOU / FIFO defense:** Zero-`unsafe` file opening relative to a folder handle with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, `fstat` regular-file + `nlink == 1` + UID ownership checks, and hookless `.git/config` parsing.
- **Reverse-proxy & VPC auth boundary:** `tapekeepd` enforces `--trusted-proxies` CIDR/IP checks before honoring `X-Forwarded-For`, explicit `--public-url`, `X-Frame-Options: DENY`, strict zero-inline CSP, off-async Argon2id, and append-only audit logs.
- **MCP indirect prompt-injection defense:** Untrusted trace bodies returned over MCP are wrapped in per-response 128-bit cryptographic nonce fences with a hard token budget, and `send_feedback` is strictly disabled by default (`E_FEEDBACK_DISABLED`).

## Non-Goals

- **Not an LLM observability SaaS or prompt-eval suite:** Tapekeep does not score prompts, run LLM judges, manage prompt templates, or proxy live model API traffic. It captures lossless post-redaction traces passively and exports clean Parquet, JSONL, chat, and regression-seed slices into downstream tools.
- **Not a key extractor:** Closed or encrypted local stores are reported as unsupported rather than reverse-engineered. So are stores in a format nobody documents, such as Windsurf Cascade `.pb` files.
- **Not a background telemetry collector:** Zero unsolicited network traffic leaves the machine; every remote endpoint and opt-in feedback action requires explicit human configuration. Amp's chats are on Amp's server, so `tapekeep up` asks before it runs the user's own `amp` program to get them.

