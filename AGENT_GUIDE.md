# Tapekeep Agent Guide

Use this guide when helping someone try Tapekeep, collect local sessions or troubleshoot an archive.

## 1. Start locally

1. For a walkthrough with sample data, run `tapekeep demo`. Stop with **Ctrl+C**.
2. With permission to inspect the user's local sessions, run `tapekeep audit --json`.
   Report counts and categories. Keep transcript text and secrets out of the response.
3. Confirm which sessions the user wants to keep before starting `tapekeep up`.
   A fresh archive imports existing sessions. Review [exclusions](README.md#top-gotchas) first.
   To keep only some repositories, run `tapekeep init --allow-repo <github.com/owner/repo>` first.
   The newest sessions load first. Older sessions continue loading in the background.
4. Preview the MCP configuration for the user's client. Add `--write` only when ready to save it.

   ```sh
   tapekeep mcp config --client claude-code
   tapekeep mcp config --client claude-code --write
   ```

   Claude Code can also connect over HTTP without a token in its configuration:

   ```sh
   claude mcp add --transport http --scope user tapekeep http://127.0.0.1:7620/mcp
   claude mcp login tapekeep
   ```

   The second command opens the Tapekeep page in the browser. The user signs in and approves there.
   Never ask for the password in the chat. With several Claude setups, such as `claude-acc1` and
   `claude-acc2`, run both commands in each. On a team server, use its `https://.../mcp` address.

   Supported clients include `claude-code`, `codex`, `cursor`, `opencode`,
   `gemini-cli` and `antigravity`.
5. Check local health. Review any diagnostic bundle before sharing it.

   ```sh
   tapekeep doctor --json
   tapekeepd doctor --bundle
   ```

## 2. Three Surfaces: CLI, MCP, and HTTP API

All core archive read, search, stats, failure, and export operations share the
same typed contract and protocol version header (`X-Tapekeep-Protocol: 1`):

| Workflow | CLI (`--json`) | MCP Tool | HTTP API (`/v1/*`) |
|---|---|---|---|
| Search sessions | `tapekeep search --query <q> --json` | `search_traces` | `GET /v1/sessions?q=<q>` |
| Inspect session | `tapekeep show <uid> --json` | `get_trace` | `GET /v1/sessions/<uid>` |
| Top tool errors | `tapekeep failures --json` | `top_failures` | `GET /v1/failures` |
| Archive stats | `tapekeep stats --json` | `trace_stats` | `GET /v1/stats` |
| Export slice | `tapekeep export --format parquet --out <p>` | `export_slice` | `GET /v1/export?format=...` |
| Opt-in feedback | `tapekeep feedback send --summary "..."` | `send_feedback` | Client-side to site `POST /api/feedback` |

Machine-readable OpenAPI 3.1 lives at `GET /v1/openapi.json`. Readiness and
Prometheus/OpenMetrics counters live at `GET /readyz` and `GET /metrics`. Behind
a proxy, `/metrics` needs an admin token.

## 3. Deterministic CLI Exit Codes and Error Recovery

In `--json` mode, errors print `{"error":{"code":"E_...","message":"...","hint":"..."}}`
to `stderr` and never corrupt `stdout`.

`tapekeep up --json` ends when the import is done, prints one JSON object and goes on recording in the background
(`recording_in_background`, `watcher_pid`). With `--once` it starts no recorder. On the first start,
`sign_in` holds the new password, which is shown only once. Give it to the user and keep it out of logs.

| Exit Code | Meaning | Common Codes and 1-Command Fixes |
|---|---|---|
| `0` | Success | Command completed cleanly. |
| `1` | Runtime or server error | `E_INTERNAL`, `E_SERVER_UNREACHABLE`: run `tapekeep doctor` and verify `tapekeepd` `/readyz`. `E_SERVICE_UNAVAILABLE`: nothing can record in the background here; the message says why. Keep `tapekeep watch` open instead. `E_DAMAGED_ENTRIES`: `tapekeep export` wrote the file, but some entries are damaged in the archive; the file names them. |
| `2` | Usage or validation error | `E_USAGE`, `E_INVALID_INPUT`, `E_PROTOCOL_MISMATCH`: upgrade matching `tapekeep` / `tapekeepd` major protocol version (`X-Tapekeep-Protocol: 1`). |
| `3` | Auth or permission denied | Check local permissions. |
| `4` | Resource not found | `E_NOT_FOUND`: run `tapekeep search --json` to list valid session UIDs. |
| `5` | Conflict or rate-limited | `E_CONFLICT`, `E_RATE_LIMITED`: respect `Retry-After` backoff; spool retries idempotently. |

## 4. Default-OFF Opt-In `send_feedback`

`send_feedback` executes strictly client-side inside `tapekeep` and `tapekeep mcp`
(`tapekeepd` never sends outbound feedback). It is **OFF by default**
(`feedback.enabled = false`).

- Coding agents must **never** silently enable feedback.
- If `send_feedback` returns `E_FEEDBACK_DISABLED`, ask the human whether they
  want to preview and opt in:
  ```sh
  tapekeep feedback send --category bug --summary "..." --dry-run
  tapekeep feedback enable
  ```
- Every report runs through fail-closed secret and path redaction, contains zero
  machine fingerprint IDs, solves a short SHA-256 proof-of-work challenge, and
  posts over HTTPS to `https://tapekeep.dev/api/feedback`.

## 5. Safe Upgrades, Backups, and Clean Uninstall

- Forward SQLite migrations automatically create a WAL-consistent `0600`
  pre-migration snapshot (`<db>.pre-v<target>.bak`) before altering schema.
- Manual backup and restore:
  ```sh
  tapekeepd --db ./tapekeepd.db backup ./tapekeepd-backup.db
  tapekeepd --db ./tapekeepd.db restore ./tapekeepd-backup.db
  ```
  Stop the server before a restore. The archive it replaces is kept as
  `<db>.pre-restore-<time>.bak`; restore that file to undo it.
- Update to the newest signed release and restart what was running (`--check`
  only looks; `--auto on|off` for the background service, off by default):
  ```sh
  tapekeep update
  ```
- Clean uninstall (preserves user archive data unless `--purge-data` is passed):
  ```sh
  tapekeep uninstall
  ```
  It also takes this install's `tapekeep` entry out of the MCP client configs
  (`--dry-run` lists them) and leaves everything else in those files alone.
