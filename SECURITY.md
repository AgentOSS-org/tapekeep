# Security Policy

## Supported Versions

Security fixes are released on the latest `1.0.x` minor line.

## Reporting a Vulnerability

Never open a public GitHub issue for a suspected security vulnerability.
Report privately using one of these channels:

1. GitHub Private Vulnerability Reporting on this repository.
2. Email `contact@agentoss.org` with reproduction steps, affected binary
   (`tapekeep` or `tapekeepd`), and any redacted `doctor`
   diagnostics.

Target acknowledgement time is 48 hours.

## Core Security Boundaries

- **Fail-closed client-side redaction:** `tapekeep` scrubs secrets on the local
  machine before writing to disk spool or sending over the network. Any invalid
  custom regex halts capture immediately with zero silent passthrough.
- **Symlink and TOCTOU defense:** on Linux and macOS, a harness file is opened
  relative to a handle on its folder, with `O_NOFOLLOW | O_NONBLOCK`. `S_ISREG`,
  `nlink == 1`, and owner UID match are read from the handles. On Windows the
  opened file must be the same one that was checked for links. `.git/config` is
  parsed in pure Rust without invoking `git`.
- **Amp is the one tool that no longer keeps its chats on disk:** they are on Amp's
  server. `tapekeep up` asks once whether it may run your own signed-in `amp`
  program to get them. Without a yes it does not.
- **Fail-closed transport:** plain `http://` is permitted only on explicit
  loopback (`127.0.0.1`, `localhost`, `[::1]`). Off-loopback hosts require
  `https://`, disable HTTP redirects, and ignore ambient proxies on loopback.
- **Zero telemetry and default-OFF feedback:** `tapekeepd` makes zero outbound
  network calls. Optional `send_feedback` on `tapekeep` CLI and MCP is strictly
  OFF by default (`feedback.enabled = false`) and requires explicit human
  opt-in. Tapekeep looks for a new version only when you run `tapekeep update`
  or turn on `tapekeep update --auto on`, and it sends nothing about you.
- **Signed, forward-only updates:** `tapekeep update` runs the installer that is
  built into the program, installs only what the signed `releases.json` lists
  for a newer version, and never goes back to an older one.
- **MCP indirect prompt-injection defense:** `/mcp` exposes a read-only surface
  wrapped in per-response random 128-bit nonce fences with delimiter escaping,
  `_meta.taint` tags, hard 16k token ceilings, and HMAC-bound `Mcp-Session-Id`.
- **VPC operator auth:** Argon2id hashing runs on bounded blocking threads off
  Tokio workers with per-IP/handle lockouts, `HttpOnly` session cookies,
  transaction-bound token revocation, and append-only audit logging.
- **Private exports, diagnostics and backups:** on Unix, `tapekeep export --out`,
  `tapekeepd doctor --out` and `tapekeepd backup` create owner-only (`0600`)
  files and tighten pre-existing regular files before writing. `tapekeepd backup`
  copies the full SQLite archive, including operator password hashes and token
  hashes and prefixes, so treat backups like private database dumps.
