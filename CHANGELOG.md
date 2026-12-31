# Changelog

All notable changes to Tapekeep are documented in this file. Format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [1.2.0] - 2026-12-31

### Added

- **Per-developer collector status.** `tapekeep watch` now sends periodic heartbeats (`POST /v1/collector/heartbeat`) and a shutdown notice on exit; `GET /v1/collectors/status` reports whether each team member's recorder is `recording`, `stopped`, `offline`, or `never`, surfaced in the console header and developer sidebar.
- **Estimated trace & span costs.** Sessions with known model and token counts now receive estimated `cost_usd` values marked with `cost_estimated: true` at ingest (always overridden by reported costs) across SQLite, PostgreSQL, `v_traces`, and `v_spans`, and the console distinguishes estimated costs visually (`~$…` / `est.`).
- **Signals & cost backfill.** Added `POST /v1/signals/backfill`, `tapekeep signals backfill`, and a "Backfill existing traces" button in the Signals view to idempotently evaluate enabled signal rules and fill missing estimated costs across existing visible sessions.
- **Console column tooltips & clearer time label.** Added accessible keyboard- and click-safe help tooltips across Traces, Signals, Evals, and SQL tables, and renamed the trace list `Latency` column to `Duration`.
- **Trace signal findings & guided console forms.** Flagged traces now display a Findings strip above the waterfall with row/overview flags, a `Flagged` filter, jump-to-span controls, and inline span evidence callouts (including distinct `[REDACTED:<type>:<hex>]` secret breakdowns). Replaced the raw JSON signal modal with a guided 3-step Signal Rule Builder (with built-in syntax guide, live regex/threshold testers, dry-run preview, and an agent-proposals review inbox) and redesigned the Score (with Undo), Dataset, and Admin Mint Token forms.
- **Custom deterministic signals, rule previews, and agent proposals.** Added two zero-LLM custom signal kinds (`event_match` for span/tool/text patterns and `trace_metric` for numeric/string trace thresholds), `POST /v1/signals/preview` for dry-running unsaved rules, and a `signal_proposals` review workflow across REST (`/v1/signals/proposals`, owner/admin `approve` and `dismiss`), MCP (`preview_signal`, `propose_signal`, `list_signal_proposals`), and CLI (`tapekeep signals preview`, `propose`, `proposals`, `approve`, `dismiss` with typed rule flags and `--json` parity).

### Changed

- **Improved `secret-in-prompt` & finding accuracy.** Built-in `secret-in-prompt` now counts distinct `[REDACTED:<type>:<hex>]` markers once (avoiding double-counting between text and raw JSON), attaches matching `event_uids` and `secret_kinds`, and raises its untouched default severity from `info` to `high`. `scope-drift` and `latency-spike` findings also include matching `event_uids`, and signal backfill estimates missing costs before evaluating rules.

### Fixed

- **SQL Workbench run confirmation & console error display.** `Run Query` now confirms every run with a live attempt counter and timestamp even on sub-millisecond queries, places SQL errors inline directly beneath the editor with a stale-result badge on prior results, surfaces structured server remediation hints across the console, keeps export and dataset-case errors in-page without losing context, clears stale rows on failed trace filters, and dismisses the admin token banner when that token is revoked.

## [1.1.0] - 2026-12-31

### Added

- **Guided setup.** The installer now opens a short interactive setup (`tapekeep setup`) that finds your AI coding sessions, sets up a local archive or team server, starts recording in the background, and lets you connect AI coding tools via MCP. Run `tapekeep setup` again at any time to change settings.
- **Signals, scores, evals, and read-only SQL.** Tapekeep automatically flags common agent issues (`retry-loop`, `cache-thrash`, `secret-in-prompt`, `scope-drift`, `latency-spike`), lets you score sessions and spans, compare eval runs from the CLI (`tapekeep eval`) or console, and query your archive with read-only SQL (`tapekeep sql` and MCP).
- **Live observability views and tracing SDKs.** The web console streams new traces live, shows nested span waterfalls with time-to-first-token markers, and adds Signals, Evals & Datasets, and SQL & Dashboards views. Zero-dependency Python and TypeScript SDKs can send OpenTelemetry spans directly to Tapekeep.
- **Server self-update.** Operators can check for and install signed updates directly with `tapekeepd update`.

### Changed

- **Faster signed install.** `install.sh` reuses connections and prefers `.tar.xz` archives when published, finishing verification and opening `tapekeep setup` in under 15 seconds on a 10 Mbit/s connection.
- **Shorter help.** `tapekeep --help` now fits in an 18-line pane with everyday commands grouped under `Get Started` and `Manage` (run `tapekeep help --all` for every subcommand), and `tapekeepd --help` groups server commands onto one screen.

### Fixed

- Fixed a race where two concurrent `tapekeep up` runs could leave a second background watcher waiting on `watcher.lock` and taking over after `tapekeep down`.

## [1.0.8] - 2026-12-30

### Changed

- `tapekeep --help` now groups subcommands into four sections (Quick Start, Search & Export, Collect & Connect, and Manage & Diagnostics) for faster scanning.
- `tapekeep demo` automatically picks an open loopback port when `--port` is omitted and default port `7620` is already occupied (for example by a running `tapekeep up`). Explicit `--port <N>` still requires that port.
- `tapekeep search` now notes when results are capped by `--limit` and suggests passing a higher `--limit` (or narrowing filters at the server maximum), while keeping `--json` output unchanged.
- `tapekeep export --out -` now streams exported bytes directly to stdout without creating a `-` file or printing status text to stdout. Combining `--out -` with `--json` returns a structured `E_INVALID_INPUT` error.
- `tapekeep export --repo <slug>` and `tapekeep search --repo <slug>` now suggest matching host-prefixed repository slugs from the archive (such as `github.com/acme/orders-api` when you pass `acme/orders-api`) when 0 sessions match.

### Fixed

- `tapekeep ingest --flush` now wakes a running background watcher and waits for queued uploads to drain before returning instead of leaving entries pending.
- `tapekeep init --json` now prints valid JSON instead of plain text, and `tapekeep watch --once --json` emits JSON while `completions --json`, `demo --json`, and continuous `watch --json` return structured `E_INVALID_INPUT` errors instead of silently ignoring `--json`.
- Re-running `tapekeep init` without `--all-repos` or `--allow-repo` (for example `tapekeep init --namespace ...`) now preserves the existing `capture_all_repos` setting instead of resetting it to `false`.
- One-shot read-only commands such as `tapekeep discover --claude-dir <missing>` now report that the missing directory was skipped instead of promising to read it when it appears.
- Clarified in `tapekeep up --help` and `tapekeep up --once` output that `--once` keeps the local `tapekeepd` archive server running without starting a background recorder.

## [1.0.7] - 2026-12-30

### Changed

- `tapekeep up` gives your prompt back when the import is done and goes on recording in the background. On macOS, and on Linux with `systemd --user`, it uses the user services. On Windows, in containers and wherever those services don't work, it starts a background process of its own, which you start again with `tapekeep up` after a restart of the computer. `tapekeep down`, `tapekeep update` and `tapekeep uninstall` take care of that process too.
- `tapekeep up --background` is gone, because plain `tapekeep up` does that now. Take the option out of your scripts. To record in an open window, run `tapekeep up --once` and then `tapekeep watch`.
- `tapekeep up --otlp-listen` is gone. `tapekeep watch --otlp-listen` does the same and works next to `tapekeep up`.
- `tapekeep up --json` works without `--once` and also names what records: `recording_in_background`, `watcher_pid` and `watcher_log`. `tapekeep down --json` has `stopped_watcher_pid`, and `tapekeep update --json` has `watcher_restarted`.
- Tightened `tapekeep up` first-run output: aligned harness counts and login prompts, shortened summary lines, added the `MCP` endpoint next to `Dashboard` and `Search`, and removed redundant username output.
- `tapekeep harnesses add <harness> <path>...` now accepts multiple folders in one command, so unwatched Claude Code profiles are printed as a single copy-pasteable line.

### Fixed

- `tapekeep up` with `--state-dir`, `--config-dir` or `--db` of its own leaves the user services of your other archive alone.
- `tapekeep up --workspace` saves the full path, so the folder is still found when Tapekeep starts from another one.
- Fixed a stray blank `! ` warning line in `tapekeep up` when a multi-line notice contained a leading blank line, and aligned the saved-login confirmation with the rest of the card.

## [1.0.6] - 2026-12-30

If you run a team server or upgrade from an earlier version, please update.

### New

- Claude Code and other MCP clients can connect to `/mcp` with a browser sign-in instead of a pasted token: `claude mcp add --transport http tapekeep http://127.0.0.1:7620/mcp`. You sign in on a Tapekeep page and approve the app. It gets its own `mcp_read` token, which an owner or admin can revoke. The audit log records it as `oauth.token_issued`.

### Privacy

- On Unix, `tapekeep export --out`, `tapekeepd doctor --out` and local status files are written owner-only (`0600`), and `tapekeepd backup --help` notes that backups contain operator password hashes and token hashes.
- More ways to write a secret are hidden: `--token X`, `--secret X`, `docker login -p`, `redis-cli -a`, `http -a`, `DB_PASS`, `MYSQL_PWD`, `pass` and `pwd` in JSON, any `Authorization` value, `PRIVATE-TOKEN`, `X-Vault-Token` and other `*-Token` or `*-Secret` headers, tokens and unescaped passwords in URLs, `.netrc`, Azure `AccountKey`, YAML blocks, SQL passwords, age keys, Telegram bot tokens, `otpauth://` links and some passwords and keys under 8 characters. Working folders such as `PWD=/home/me` and placeholders such as `--token <TOKEN>` stay readable. Chats that are already in the archive stay as they are.
- An unknown name in `redact.toml`, such as `[[custom_rule]]` for `[[custom_rules]]`, or an empty `pattern` stops with an error. Before, the rule was silently left out.
- A `.traceignore` rule with an accent matches a folder however its name stores the accent.
- `tapekeep up` keeps the repositories you chose with `tapekeep init --allow-repo`, imports only those, and shows which ones it collects. Before, it switched your saved choice to all repositories without saying so. If you ran `up` with a list before, run `tapekeep init --allow-repo` with your repositories once more. What is already in the archive stays there. Without a list, `up` still imports everything.

### Security

- A bare or made-up `[REDACTED:` marker in session text no longer causes secret redaction to skip secrets after it. Only a closed `[REDACTED:<rule_id>:<8 hex>]` marker matching a compiled rule is treated as already redacted (GHSA-vj6v-76rx-gf5h).
- A team server checks the upload token before it unpacks or reads an upload. Before, requests with a made-up token could fill its disk and use over 1 GB of memory. It now notes refused tokens in the audit log at most once a minute for each address, and at most 20 times a minute in total. An `Idempotency-Key` may have at most 200 printable ASCII characters.
- Wrong passwords tried by others no longer lock you out at an address you signed in from in the last 30 days, as long as the server has not restarted since. `tapekeepd reset-password` now also ends a lock at once, while the server is running.
- The server refuses sign-in, sign-out and token changes that another website, or another port of the same computer, sends through your browser. Behind a reverse proxy that changes the `Host` header, set `--public-url` to the address people open.
- `tapekeepd serve` marks the sign-in cookie `Secure` when `--public-url` starts with `https://`, also without `--secure-cookies`.
- `tapekeepd serve` refuses to start when an entry in `--trusted-proxies` is no IP address or range, such as `localhost` or `10.0.0.0/99`. Before, it ignored the entry, and everybody behind that proxy shared one sign-in limit.
- A session that you may not see is answered with 404, exactly like one that does not exist. Before, the 403 showed that it exists.
- When an owner or auditor finds other people's private sessions with a search, the audit log says which ones (`session.audit_search_private`). The words of the search are not logged.
- `tapekeepd init --help` and `reset-password --help` no longer show a password that is set in the environment.
- The limit of 16,000 tokens for an MCP answer also holds for Chinese, Japanese, emoji and other text outside ASCII, which now counts as one token per character. Such answers hold up to four times less text than before.
- Text from a saved chat can no longer send escape codes to your terminal through `search`, `show`, `failures`, `stats`, `audit`, `preview`, `status` or an error message, also when the output goes through a pipe. `--json` still gives every character, escaped.

### Changed

- `tapekeepd token mint` and `tapekeepd user add` refuse a `--team` that does not exist and name the ones that do. Add `--create-team` to make a new one. Before, a typo made a team that nobody could open. If your team is not called `engineering`, scripts now need `--team`.
- `has_error=false` in the API and in MCP lists only sessions without errors. Before, it did nothing.
- `/v1/sessions` and `/v1/export` answer 400 when `limit`, `offset` or `has_error` cannot be read or is out of range. Before, `limit=abc` cut an export to 50 sessions without saying so. `/v1/sessions` takes at most `limit=5000`.
- An `Idempotency-Key` that is used again with other events gets 409 `E_CONFLICT`. Before, the new events were dropped with 200. If only the session details differ, it still counts as a repeat, because `tapekeep` sends such repeats. The archive gets one new column when the new version first opens it.
- `tapekeep login` asks the server about a new token before it replaces the saved one, and keeps the old one if the new one is refused. `--force` skips the question. If the server cannot be reached, the token is saved with a note.

### Fixed

- `tapekeep up` restarts its server when it finds another version of `tapekeepd` running, and says so. Before, the old server went on after an update, without the new version's fixes. If you started `tapekeepd` yourself, its options no longer apply after that.
- A `redact.toml` that cannot be used stops with `E_INVALID_INPUT` and exit code 2, and the message names the file and the reason. Before, it could ask for a valid server URL.
- After Ctrl+C, `tapekeep up` says that `tapekeep down` stops the server.
- The page "This server does not know the app" names the command that helps in Claude Code, `claude mcp logout <name>`.
- The MCP endpoint and `tapekeep mcp` take batches of up to 50 messages. The endpoint answers notifications with 202 and no body, and refuses messages without `"jsonrpc": "2.0"`.
- `tapekeep login --json` and `tapekeep ingest --json` print JSON.
- Unknown addresses, wrong HTTP methods and incomplete sign-in forms get the same JSON error as everything else.
- `Authorization: bearer` works in any case, not only as `Bearer`.
- A `.traceignore` over 64 KiB is reported as a rule file that is too large, not as a chat of 0 MB.
- Repeated OpenTelemetry messages and reused tool-call IDs are indexed instead of rescanned linearly, keeping large sessions fast.
- `tapekeepd restore` can be undone. Every restore keeps the archive it replaces in a new file, `<archive>.pre-restore-<time>.bak`, and never overwrites an earlier one. Before, restoring from that safety copy destroyed it.
- The safety copy that `tapekeepd restore` makes also has the newest chats after a crash. If the copy cannot be made, nothing is restored.
- `tapekeepd restore` refuses while a server runs on that archive, and a server that starts during a restore waits a moment or refuses. Before, chats uploaded afterwards were lost.
- `tapekeepd restore` refuses an empty file, a database that is not a Tapekeep backup, and a backup from a newer Tapekeep. Before, it replaced the archive with them.
- `tapekeepd backup` refuses to write over the archive itself. Before, this could damage the archive of a running server.
- Opening an archive no longer makes a folder private that was there before. Only a folder that Tapekeep creates gets mode `0700`.
- `tapekeepd compact` stops with an error when another program holds the archive, and shows how much space it really saved.
- Switching OpenTelemetry receiver settings holds the waiting-message lock across the flush and swap, so messages arriving during a change cannot land on the wrong server.
- `tapekeep uninstall` takes this install's `tapekeep` entry out of the config of every MCP client that `tapekeep mcp config --write` changed, and `--dry-run` lists it. Other entries and your later edits stay, and the backup from before Tapekeep is named.
- `tapekeep up --background` and `tapekeep service install --enable` report `E_SERVICE_UNAVAILABLE` and exit with 1 if the background service cannot start. Before, it was `E_INVALID_INPUT` with exit code 2.
- `tapekeep ingest` skips a JSON object without any message field, such as `{}`, and names its line. Skipped lines now end in `E_INVALID_INPUT` with exit code 2 and a hint about one JSON object per line, instead of `E_INTERNAL` with exit code 1.
- `tapekeep ingest --help` shows an example line and points to the guide.
- `tapekeep audit` leaves out the folders that a `.traceignore` excludes, like `preview` and `up` do, and says how many sessions it left out.
- A small compressed OpenTelemetry request can no longer make Tapekeep use gigabytes of memory. A protobuf request with more than 100,000 records and attributes is refused with 413, and at most two large requests are decoded at once.
- An OpenTelemetry request with a wrong gzip checksum is refused. Before, its content was stored.
- An OpenTelemetry request with damaged chunked encoding gets a 400 at once. Before, it waited 10 seconds and closed without an answer.
- `install.sh` says that a proxy, VPN or firewall may be the reason when a download is refused with 403, and where to download by hand. If a sign-in page comes back instead of a release file, it says so and no longer reports a wrong signature.
- `tapekeep export --format chat-openai` and `chat-anthropic` keep the tool arguments, names and ids of sessions that came in through `tapekeep ingest`. Before, the arguments could become one line of text under `summary`.
- `tapekeep up --once --json` and `tapekeep up --background --json` print one JSON object, also at the first start, where it holds the new password. `tapekeep up --json` alone stops with `E_INVALID_INPUT`, because it would never finish. Before, all of them printed text.
- `tapekeep ingest --json` says when your repository list held everything back, with `E_INVALID_INPUT` and exit code 2. Before, it was `E_INTERNAL` with a hint about `tapekeep doctor`. Without `--json` the exit code is now 2 as well.
- Shell completions for bash, zsh and fish know `amp` and `update`.

### Thanks

@Pierre-Gronau-ndaal reported the redaction placeholder bypass (GHSA-vj6v-76rx-gf5h) fixed in this release.

## [1.0.5] - 2026-12-28

### Privacy

- Passwords passed after `--password`, `--passwd`, `--passphrase`, or `sshpass -p` (with or without quotes) are hidden before anything is stored or sent.

### Fixed

- Sign-in tries over IPv6 are counted per `/64` block, so rotating addresses within one block no longer gets past the per-address limit.

### Thanks

@Pierre-Gronau-ndaal suggested the ThreadSanitizer concurrency CI job added alongside the Loom models (#42).

## [1.0.4] - 2026-12-28

If you run a team server or share raw exports, please update.

### Security

- A token that may upload can no longer make a team server's archive unreadable with false token counts (GHSA-7fjg-g47v-8r45). When 1.0.4 opens an archive that has such counts, it repairs it.
- A password or pass phrase in quotes is hidden up to its closing quote, also when it holds spaces, commas or semicolons (GHSA-77hg-j5q3-hgcv). Before, the part after the first such character stayed readable. Chats that are already in the archive stay as they are.
- In a raw export, every session has a plain file name of its own (GHSA-v939-jp95-6g4m). Before, a made-up session id could name a place outside the folder you unpack into. The server also refuses new uploads with such ids.

### Fixed

- `cargo install tapekeep-cli` and `cargo install tapekeep-server` get the newest version again. 1.0.3 of these two is missing on crates.io, because the command-line program could not be built from its package there. If you run a team server that you installed with cargo, please update it, because it misses the sign-in fix of 1.0.3. Each version now also takes only its own parts, so a half-finished release no longer breaks `cargo install` of the version before.
- `tapekeep down` says so if `tapekeep up` is still open in another window.
- On Windows, the installer stops with a message after 30 seconds without an answer. Before, it could wait forever.
- `/v1/openapi.json` lists `/v1/me`, `/v1/admin/overview` and `/v1/admin/tokens` too.
- An upload, a new token or an MCP request that the server cannot read gets an error with a code, a message and a hint, like every other error. Before, it was plain text.
- The guide, the console and `tapekeepd token mint --help` say what each kind of token can do. `read`, `mcp_read` and `export` always allowed the same reading; now the texts say so.
- A damaged log with an impossible number of tokens no longer adds a wrong count. Such a number counts as zero.
- The databases of Cursor, Goose, OpenCode, Grok, Cline and Antigravity get the protection that log files got in 1.0.3: a folder swapped for a link while Tapekeep opens a file no longer leads it to another file.

### Thanks

@Pierre-Gronau-ndaal reported the crates.io, API, error format, token scope, overflow and database opening issues fixed here.

## [1.0.3] - 2026-12-24

If people outside your network can reach your team server, please update it.

### New

- `tapekeep update` installs the newest signed version and starts the server again. `--check` only looks. On Linux and Mac, `--auto on` lets the background service look once a day; it is off unless you turn it on. Both show a link to what the new version changes.
- Chats from Codex CLI 0.22 to 0.31 are saved now. Before, Tapekeep read nothing in those logs and did not say so. A chat from 0.21 or older names no folder, so `.traceignore` can't be checked; it is left out, and `tapekeep status` counts it.

### Team servers

- Many wrong passwords sent at the same moment no longer get past the sign-in limit, and very long usernames no longer fill memory and disk.

### Privacy

- Hiding a secret no longer breaks the saved original of an entry. Before, a `Cookie:` or `x-api-key:` line cut off everything after it in that entry, and a long number that looked like a card number left the entry unreadable for exports. A header value that stands on the next line or in the next field is hidden on purpose now, no longer by accident.
- If a folder is swapped for a link while Tapekeep opens a log in it, Tapekeep no longer reads a file from somewhere else. On Windows, a log that has a second name (a hard link) is not read any more, as on Linux and Mac.

### Fixed

- If Tapekeep may not open a folder or a log, `up`, `status` and `doctor` name it and show the command that opens it. Before, those chats were missing without a word.
- A damaged line in an old Codex log or in a Copilot chat, or a Cursor folder that begins with a letter such as `é`, no longer stops the reader.
- Long Gemini CLI chats are read much faster. Before, a chat of a few megabytes could keep Tapekeep busy for a very long time.
- `tapekeep up --background` no longer hangs for minutes when your computer's service manager doesn't answer. It stops after ten seconds and says what to do.
- If a download is blocked or missing, the installer names the address and says that nothing was installed.
- A damaged number in a Grok chat or in received telemetry is no longer taken for another number, such as 0.

### Thanks

@Pierre-Gronau-ndaal reported several of these problems and suggested most of the new tests: fuzzing, random input, thread timing, benchmarks, and a check that the redaction tests notice mistakes.

## [1.0.2] - 2026-12-24

- If you answer **n** to "Start Tapekeep now?", the installer prints commands for the archive and the demo that work in the same window.
- The sign-in page asks for your username, like the terminal does.
- `tapekeep demo` shows the address and the sign-in details first.
- The container image starts again. In 1.0.1 it could not create its database, so `docker compose up` failed.

## [1.0.1] - 2026-12-23

This patch changes how Tapekeep handles session history when you join a team. Keep 1.0.0 local. Update before connecting to a team server and review the repositories you share.

### If you connected 1.0.0 to a team server

Version 1.0.0 could send earlier chats and sessions from other repositories even with `--allow-repo`. Updating cannot recall those sessions. Ask the server administrator to review the archive and rotate any exposed credentials.

Run `tapekeep status` to check the repositories you share. Existing settings that include all repositories stay in place. To select specific repositories, run `tapekeep init --allow-repo github.com/acme/api` with your own repository name. Repeat `--allow-repo` for each one.

### Session privacy

- Joining a team preserves your repository choices while the collector is running. `login` no longer silently carries a local archive’s all-repositories setting to a team.
- `connect` asks which repositories to share and lists chats excluded by `.traceignore`. `up` asks before leaving a team.
- The telemetry receiver filters repeated history when you join. A repeated question, an unseen history or a conversation split just after a prompt may still look new. Explicit `ingest` imports its input regardless of age.
- Tapekeep recognizes more service keys, sign-in codes and credentials in URLs. Review the text before you share it. Some credentials can remain readable, including fragments after separators. Updating leaves existing archive contents unchanged.

### Using the archive

- The shell installer leaves linked startup files alone and prints a PATH command for the current terminal.
- The installer on PowerShell 7.4 and later passes the original file bytes to OpenSSH. This fixes a signature check that could reject a valid download.
- Interactive installers offer to start Tapekeep. The first run shows import progress and a summary. The audit counts distinct redaction matches. The count can differ from the number of actual credentials.
- During import, **Ctrl+C** gives the collector time to save pending telemetry before it exits.
- `status` and `doctor` report whether Tapekeep is recording new chats. Background startup reports unavailable recording services. `down` works without an external `kill` program.
- `search` and `failures` fit their tables to the terminal width. Wide emoji and combining characters can still affect alignment.
- The console displays long outputs in smaller sections and keeps the full text available for copying.

### Updating from 1.0.0

For an interactive collector, press **Ctrl+C** and run `tapekeep down` before replacing the programs. **Ctrl+C** alone leaves the server running. Restart the collector after installation.

Restart managed services after replacing their programs. On a computer connected to a team, restart the existing collector service. Running `tapekeep up` starts a local archive.

## [1.0.0] - 2026-12-22

The first release. Tapekeep records the sessions of your AI coding tools into one archive that you host and can search.

### Known issues
- **Teams: please wait for 1.0.1 before you connect Tapekeep to a team server (`tapekeep connect` or `tapekeep login`).** After `tapekeep connect` or `tapekeep login`, the team can receive chats you did not choose: chats from before you joined, and new chats from other repos. Using Tapekeep by yourself is not affected.
- Keys of these services are not recognized yet when they stand alone in a chat, and are saved readable: Cerebras, Figma, Fireworks, Groq, Linear, Notion, NVIDIA, Perplexity, Replicate, Sentry, Supabase, Tavily and Vercel. The same is true for sign-in codes of Codex CLI and Google.
- Chats of Codex CLI 0.31 and older are not read yet.
- After an update, run `tapekeep down` once, then `tapekeep up`. Until then the old server keeps running.
- Log files that your user may not open, for example after running a tool with `sudo`, are left out without a message.
- Only with `--otlp-listen`: if you stop Tapekeep with Ctrl+C while an import is running, a repeated prompt from the last ten seconds can be lost. The log files of your tools are not affected.

### Recording
- Reads the logs your tools already write, read-only. Nothing to change in the tools themselves.
- Amp is the exception: it keeps its chats on its own server. `tapekeep up` asks once whether your own `amp` program may fetch the ones made on this computer. `tapekeep amp off` or `on` changes your answer later.
- Works with Amp, Antigravity, Claude Code, Cline, Codex CLI, Cursor (now Grok Build), Gemini CLI, GitHub Copilot (VS Code and CLI), Goose, Grok 1 and Grok 2 in the terminal, Kilo Code, OpenCode, Pi and Roo Code.
- Saves prompts, replies, tool calls and their results, errors, times, token counts and the repository. The same log gives the same archive, however often it is read.
- When a tool starts a helper agent, the helper gets a session of its own, linked to the chat that started it.
- When you fork a chat in the Cline CLI, Codex CLI, GitHub Copilot, Kilo Code 7 or OpenCode, the tokens of the shared part are counted once, in the older chat. Outside Codex CLI, the fork keeps the copied messages, so you can read each chat on its own.
- When you fork a Grok chat, the shared part is saved once, in the older chat.
- When you fork a Claude Code chat, the tokens of the shared part are counted once, in whichever of the two chats Tapekeep reads first.
- `tapekeep up` starts an archive on your own computer, brings in the sessions already there and keeps recording, in every repository. `--background` keeps it running with systemd on Linux or launchd on macOS; `tapekeep down` stops it, and `tapekeep up --port` moves it to another port.
- On the first start the newest sessions come first, and you can look at them while older ones are still being read.
- `tapekeep connect` sends sessions to a team server instead. Please read the first known issue above before you use it.
- Offline, sessions wait on your disk, 512 MiB by default, and are sent later.
- More than one folder per tool: `tapekeep harnesses add`.
- `tapekeep ingest` brings in sessions from any other tool as JSON lines. The [import guide](docs/guide.md#import-your-own-sessions) describes the format.
- `tapekeep watch --otlp-listen` receives OpenTelemetry over HTTP from tools on your own computer.

### Privacy
- Keys, tokens, passwords and card numbers that the rules recognize are removed on your computer, before anything is stored or sent. If the rules can't load, nothing is sent.
- `tapekeep init` limits recording to the repositories you name. A session is then saved until it enters a repository that is not on your list, and `tapekeep status` says where it stopped.
- A `.traceignore` file in a repository leaves out all or some of its folders. `tapekeep preview` shows what would be removed, without saving anything.
- `tapekeep audit` shows secrets lying in your logs, sessions about to be deleted, and what your tokens would cost at the makers' list prices. Models it has no price for are named, not guessed. It changes nothing and sends nothing.
- No telemetry. Sending feedback is off until you turn it on.

### Searching and exporting
- Web console with a session list, a timeline of each session and the most common failures.
- The session list folds helper agents under the chat that started them, and the timeline links to them when the tool's log says which call started them.
- The terminal, the MCP server and the exports also say which chat a helper belongs to.
- `tapekeep search`, `show`, `failures` and `stats` in the terminal, all with `--json` and fixed exit codes for scripts.
- MCP server, so a coding agent can search past sessions itself. `tapekeep mcp config` sets it up for Claude Code, Codex, Cursor, OpenCode, Gemini CLI and Antigravity.
- HTTP API, described at `/v1/openapi.json`.
- Export as JSON lines, Parquet, OpenAI chat, Anthropic chat, eval cases, or the raw logs with secrets removed.

### Running a team server
- `tapekeepd` stores in SQLite, or in PostgreSQL 16 or newer.
- People sign in with a name and password. Each token has one purpose, such as sending or reading, and can be limited to some repositories. Turning a person off ends their logins and tokens, and you can turn them on again, with new tokens. A log keeps who did what.
- `backup` and `restore` for SQLite. Before a later version changes a SQLite archive, the server copies it. PostgreSQL archives are not copied: back them up yourself first.
- `/healthz`, `/readyz` and `/metrics` for monitoring, and `tapekeepd doctor` for a report without secrets.

### Installing
- Linux and macOS on x86-64 and ARM64, and Windows on x86-64. Every system gets both programs, `tapekeep` and the server `tapekeepd`. The installers check a signature and checksum before they install anything.
- `tapekeep demo` opens a sample archive and removes it when you stop it.
- `tapekeep uninstall` removes the programs and keeps your archive.

### Known limits
- Search covers everything that you and the agent wrote. Of a tool's output it covers only the first 512 characters for Claude Code and Codex CLI, and the first 2,048 for Cline. The whole output is saved and shown.
- The Parquet export holds only that short text of a tool's output. JSON lines and the raw logs hold all of it.
- Windows has no background service yet: run `tapekeep up` and keep that window open.
- Windsurf is not supported.
- In VS Code's classic Copilot chat, the input token count is too low and helper agents have no token counts, because VS Code doesn't write them down. What a helper says between its tool calls is saved only for about the 20 most recent chats of each workspace, because VS Code keeps no more. Its default mode is not affected.
- OpenTelemetry over gRPC is not supported, and metrics are not stored. Telemetry also holds less than a tool's own log, so for Claude Code, Codex and Gemini CLI the log is the better source.
- With a list of allowed repositories, Tapekeep goes by the folder the tool writes in its log. A command that reads a file of another repository by its full path is still saved.
- In forks made with older GitHub Copilot versions, which don't note tokens for each call, the copied tokens count twice.
- If the older chat was deleted before Tapekeep read it, a fork's shared tokens are missing, except in Claude Code and Grok.
- If a Codex CLI log has no start times for its turns, a fork still counts the copied part again.
- Token counts and the model of a Cursor chat are saved when Cursor writes them down. Its current version can leave out the counts and write only "default" as the model.
- A chat whose file is very large is not saved: over 512 MB for GitHub Copilot in VS Code, over 64 MB for Cline, Gemini CLI, Roo Code and the older Kilo Code extension. `tapekeep status` names the file.
- When Codex agents write to each other, those messages are saved without their text.
- The Cline 3 extension keeps no log for its helper agents, so their work can't be saved as sessions of their own.
