<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://tapekeep.dev/brand/banner-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://tapekeep.dev/brand/banner-light.svg">
    <img alt="Tapekeep" src="https://tapekeep.dev/brand/banner-light.svg" width="760">
  </picture>
  <p><strong>Search your coding sessions across tools.</strong><br>
  Tapekeep reads local session files, redacts recognized secrets on your machine and saves the results in a searchable archive. Find the command that fixed a build, inspect a failed tool call or export a session as JSONL or Parquet.</p>
  <p>
    <a href="./LICENSE"><img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-blue.svg"></a>
    <a href="https://tapekeep.dev"><img alt="Website" src="https://img.shields.io/badge/docs-tapekeep.dev-141312"></a>
  </p>
  <p>
    <a href="https://tapekeep.dev">Website</a> ·
    <a href="https://tapekeep.dev/docs">Docs</a> ·
    <a href="https://tapekeep.dev/security">Security</a> ·
    <a href="./CONTRIBUTING.md">Give feedback</a> ·
    <a href="./AGENT_GUIDE.md">Agent Guide</a>
  </p>
</div>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://tapekeep.dev/brand/console-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="https://tapekeep.dev/brand/console-light.png">
    <img alt="Tapekeep archive console showing a session with sample data" src="https://tapekeep.dev/brand/console-light.png" width="840">
  </picture>
  <br><em>Inspecting a tool call in the archive console with sample data.</em>
</p>

> [!WARNING]
> **Use 1.0.0 locally. Wait for the 1.0.1 fix before connecting to a team server.**
> `tapekeep connect` and `tapekeep login` can share earlier chats and sessions from other
> repositories. Some API keys and sign-in codes can also remain readable in an archive.
> [Check the known issues](CHANGELOG.md#known-issues) before collecting or sharing sessions.

## Try Tapekeep with sample data

The installers verify the downloaded release before installing `tapekeep` and `tapekeepd`.
Choose the command for your machine. You can also [build from source](#build-from-source).

**Linux or macOS**

```sh
curl -fsSL https://get.tapekeep.dev/install.sh | sh
```

**Windows x64, in PowerShell**

```powershell
irm https://get.tapekeep.dev/install.ps1 | iex
```

Open a new terminal if your shell cannot find `tapekeep`. Then run the demo.

```sh
tapekeep demo
```

Open the local address printed in the terminal. Pick a session and expand a tool call to see
its input and result. Press **Ctrl+C** in the terminal to stop the demo and discard the sample archive.

## Archive your own sessions

Run `tapekeep audit` to inspect local session files for expiring chats and possible secrets.
The audit leaves the files in place and sends nothing to a server.

On a fresh setup, `tapekeep up` starts importing existing sessions from your coding tools.
Review [which folders to exclude](#top-gotchas) first. When you are ready, start the local archive.

```sh
tapekeep up
```

Open [the local console](http://127.0.0.1:7620/sessions). Recent sessions appear first while
older sessions load in the background. Keep the terminal open while
you work. Press **Ctrl+C** to stop collection. Your archive stays on disk.
On Linux and macOS, `tapekeep up --background` runs the archive and collector as user services.

If a session is missing, run `tapekeep doctor` and check your [repository selection and ignore rules](#top-gotchas).
See the [agent guide](AGENT_GUIDE.md) for local MCP setup.

## Build from source

Use [rustup](https://rustup.rs/) to install the toolchain pinned in [rust-toolchain.toml](rust-toolchain.toml).
Run these commands in a Unix shell.

```sh
git clone https://github.com/AgentOSS-org/tapekeep.git
cd tapekeep
cargo build --release --locked -p tapekeep-cli --bin tapekeep -p tapekeep-server --bin tapekeepd
./target/release/tapekeep demo
```

## Search and export

With the archive running, use a second terminal to search, inspect failures or export traces.

```sh
tapekeep search --harness claude-code --json
tapekeep failures --limit 10 --json
tapekeep export --format parquet --out ./traces.parquet

# MCP stdio bridge (or Streamable HTTP on tapekeepd /mcp)
tapekeep mcp --url http://127.0.0.1:7620 --token "$TAPEKEEP_TOKEN"
# Tools: search_traces, get_trace, top_failures, trace_stats, export_slice, send_feedback (OFF by default)

# HTTP JSON API (OpenAPI 3.1 at /v1/openapi.json)
curl -H "Authorization: Bearer $TAPEKEEP_TOKEN" \
  -H "X-Tapekeep-Protocol: 1" \
  "http://127.0.0.1:7620/v1/sessions?limit=20"
```

Search covers everything that you and the agent wrote. Of a tool's output it covers only the first 512 characters for Claude Code and Codex, and the first 2,048 for Cline; the whole output is saved, and the console and `tapekeep show --raw` show it.

The Parquet export holds only that short text of a tool's output. JSONL and `raw-bundle` hold all of it.

## Supported coding tools

| Harness | Support | On-Disk Format / Transport | Notes |
|---|---|---|---|
| **Claude Code** | Out of the box | `~/.claude/projects/<cwd>/*.jsonl` + `subagents/` | Deduplicates repeated streaming usage by `message.id`; saves before 30-day purge. The tokens and cost of the calls that Claude Code makes by itself to shorten a long chat are not counted yet. |
| **OpenAI Codex CLI** | Out of the box | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` | Diffs cumulative token totals accurately. |
| **Cursor, now Grok Build (desktop)** | Out of the box | `globalStorage/state.vscdb` (SQLite WAL) | `SQLITE_OPEN_READONLY` micro-batches of at most 128 rows; recovers on `VACUUM`. The app was renamed on 30 November 2026 and keeps its chats in the same folder. Token counts and the model are saved when Cursor writes them down; its current version can leave out the counts and write only "default" as the model. |
| **GitHub Copilot (VS Code, CLI)** | Out of the box | `~/.copilot/session-state/*/events.jsonl` + `workspaceStorage/*/chatSessions/*.{jsonl,json}` | Replays VS Code's change log; keeps replies, tool results, exit codes, and tokens. In VS Code's classic chat the input token count is too low, because VS Code keeps only the last request's input tokens for each prompt, and a sub-agent has no token counts, because VS Code doesn't write them; its default mode is exact. What a sub-agent says between its tool calls comes from VS Code's transcript files (`workspaceStorage/*/GitHub.copilot-chat/transcripts/*.jsonl`), which it keeps for about 20 recent chats per workspace. |
| **OpenCode** | Out of the box | `opencode.db` (SQLite) | Read-only incremental table inspection. |
| **Gemini CLI** | Out of the box | `~/.gemini/tmp/<hash>/chats/session-*.{jsonl,json}` | Reads the session file when it changes and saves only what is new. Also finds the chats in the folder that `GEMINI_CLI_HOME` names, and those from Gemini CLI's macOS sandbox (`~/.cache/.gemini`). |
| **Cline / Roo / Kilo** | Out of the box | `~/.cline/data/sessions/*`, `{claude-dev,roo-cline,kilo-code}/tasks/*` + `kilo.db` | Captures current and older Cline, Roo Code, and Kilo Code extension tasks plus Kilo CLI SQLite. |
| **Pi Coding Agent** | Out of the box | `~/.pi/agent/sessions/--<path>--/*.jsonl` | Preserves directed-tree fork `parentId` lineage. |
| **Amp** | Asks once | Your own `amp` program (`amp threads export`) + `~/.local/share/amp/threads/T-*.json` | Amp keeps its chats on its own server, so this is the one tool that needs the network. `tapekeep up` asks once; after a yes, Tapekeep has your signed-in `amp` program fetch the chats made on this computer, at the start and then every 5 minutes when something is new. Change the answer with `tapekeep amp on` or `tapekeep amp off`. Chat files that an older Amp left on the disk are read without asking. |
| **Goose** | Out of the box | `~/.local/share/goose/sessions/sessions.db` + `*.jsonl` | Read-only SQLite WAL micro-batches plus legacy JSONL tailing. |
| **Grok 1 and Grok 2 in the terminal (`grok`)** | Out of the box | Grok 1: `~/.grok/sessions/<folder>/<id>/updates.jsonl` (JSONL)<br>Grok 2: `~/.grok/agent-host/sessions/<id>/session.sqlite` (SQLite WAL) | Reads each chat's log or database: prompts, replies, thinking, tool results, exit codes, and exact tokens per prompt. A helper names its parent chat, a fork's copied history is stored once, and a Grok 1 chat continued in Grok 2 stays one session. |
| **Antigravity** | Out of the box | `~/.gemini/antigravity{-cli,}/brain/<id>/.system_generated/logs/transcript_full.jsonl` | Incremental tailer; folder, title and parent chat come from `conversations/<id>.db` and `conversation_summaries.db` beside it. A chat made with `/fork` shows only what came after the fork, because Antigravity doesn't write the earlier part into this file; it stays in the first chat, and the two aren't linked. |
| **OTLP / Generic JSONL** | 1-line flag | `tapekeep watch --otlp-listen 127.0.0.1:4318` | [OpenTelemetry](#collect-opentelemetry) over HTTP from tools on this machine, or files through `tapekeep ingest`. |
| **Windsurf (Cascade)** | Unsupported | `~/.codeium/windsurf/cascade/*.pb` | Tapekeep cannot read these `.pb` files; `discover` says so. |

### Import your own sessions

Sessions from your own agent or script go in as JSON Lines, one message per line:

```bash
tapekeep ingest --flush < sessions.jsonl
```

```json
{"session_id":"run-42","timestamp":"2026-12-20T10:00:00Z","repo_slug":"github.com/acme/api","role":"user","content":"Fix the parser"}
{"session_id":"run-42","timestamp":"2026-12-20T10:00:05Z","role":"assistant","model":"my-model","content":"Looking.","tool_calls":[{"id":"c1","name":"Read","input":{"path":"src/parser.rs"}}],"usage":{"input_tokens":900,"output_tokens":40}}
{"session_id":"run-42","timestamp":"2026-12-20T10:00:06Z","role":"tool","tool_call_id":"c1","name":"Read","content":"fn parse() {}"}
```

| Field | Meaning |
|---|---|
| `session_id` | Lines with the same id form one session. |
| `timestamp` | RFC 3339 or a Unix time. Without a zone it is read as UTC. |
| `role`, `content` | `user`, `assistant`, `tool` or `system`, and the text (or a list of OpenAI or Anthropic content blocks). |
| `repo_slug` | `host/owner/name` or the remote's URL. With an allowlist, sessions that name no allowed repo are held back. |
| `model`, `title`, `git_branch` | Optional. The title is otherwise the first prompt. |
| `usage` | Optional. `input_tokens`, `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`; OpenAI's names work too. |
| `tool_calls` | Optional, on an assistant line: `id`, `name`, `input` (or OpenAI's `function`). |
| `tool_call_id`, `name`, `is_error`, `exit_code` | On a tool line: which call it answers, the tool, and whether it failed. |
| `id` | Optional. Tells two otherwise identical lines apart. An `id` alone doesn't make two lines the same. |

You can import a file again after it has grown. A line is taken for a repeat only if all its fields are equal; their order and the spaces between them don't matter. Two equal lines in one file stay two. **Give each line a `timestamp` or an `id`:** without both, nobody can tell a repeated line from a new one, so it is stored again with every import. Lines that can't be read are listed by number, and the command then ends with an error. One line can be up to 3 MiB.

### Collect OpenTelemetry

`tapekeep watch` (or `up`) can also take OpenTelemetry logs and traces from tools on the same machine:

```bash
tapekeep watch --otlp-listen 127.0.0.1:4318
```

It speaks OTLP over HTTP, as protobuf or JSON, plain or gzip. gRPC is not supported. Metrics are accepted and not stored.

Telemetry is taken only while this command runs, so leave it running. It also works next to `tapekeep up --background`. If another program already uses the port, the command stops and says so.

**You don't need this for Claude Code, Codex or Gemini CLI on your own machine:** Tapekeep reads their log files, which hold more. When it finds the log file of a session, it leaves that session's telemetry out, so nothing is stored twice. If the log file turns up only after the telemetry was stored, Tapekeep keeps to the telemetry, and `tapekeep status` names the session under "Logs Not Read". Telemetry helps when there is no log file, for example with `claude -p --no-session-persistence`.

Claude Code sends its logs with these variables. Without the last four, Tapekeep gets no prompts, replies, tool input or repository:

```bash
export CLAUDE_CODE_ENABLE_TELEMETRY=1 OTEL_LOGS_EXPORTER=otlp
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_LOG_USER_PROMPTS=1 OTEL_LOG_ASSISTANT_RESPONSES=1 OTEL_LOG_TOOL_DETAILS=1
export OTEL_METRICS_INCLUDE_REPOSITORY=1
```

Codex needs this in `~/.codex/config.toml`:

```toml
[otel]
log_user_prompt = true
exporter = { otlp-http = { endpoint = "http://127.0.0.1:4318/v1/logs", protocol = "binary" } }
```

Gemini CLI needs this in `~/.gemini/settings.json`:

```json
{ "telemetry": { "enabled": true, "target": "local", "otlpProtocol": "http", "otlpEndpoint": "http://127.0.0.1:4318", "logPrompts": true } }
```

Some things don't reach the archive through telemetry: tool output from Claude Code and Gemini CLI, replies from Codex, the repository from Codex and Gemini CLI, and whether a command failed from Gemini CLI. You can name the repository yourself: `OTEL_RESOURCE_ATTRIBUTES=vcs.repository.url.full=https://github.com/acme/api`. With an allowlist, sessions that name no allowed repository are held back.

Any other agent works if it sends the [standard GenAI fields](https://github.com/open-telemetry/semantic-conventions-genai) (`gen_ai.input.messages`, `gen_ai.output.messages`, `gen_ai.usage.*`, `gen_ai.tool.*`). `gen_ai.conversation.id` names the session; without it, each trace is one session. Many packages leave out the text until you switch it on; for OpenAI's Python package that is `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT`. What Tapekeep does not store, it says in its answer to the sender.

A batch that is sent again is stored once. If a model call carries the whole conversation, what follows its last reply is new, and what stands before it is stored if the session doesn't have it yet. An agent and its model call that report the same prompt can appear twice if the sender doesn't say that they belong together. So can the first messages of a conversation that is sent as single log events with every call, if a request ends before the call's first reply or holds only one message. Imported messages and telemetry are shown in the order they arrive, not by their time, and telemetry that arrives shuffled can store a tool result twice.

## How the archive works

```text
[Local Harnesses] --(read-only, O_NOFOLLOW)--> [tapekeep CLI] --(redact + 0600 spool + HTTPS)--> [tapekeepd :7620]
                                                                                                   |-- SQLite WAL / Postgres
                                                                                                   |-- React 19 Console (/sessions)
                                                                                                   |-- /v1/* JSON API + /mcp
```

| Binary | Default Port | Role |
|---|---|---|
| `tapekeep` | client-only (10.4 MB) | Local collector, fail-closed redactor, offline spool, `audit`, `demo`, `up`, `export`, `doctor`, stdio `mcp` bridge |
| `tapekeepd` | `127.0.0.1:7620` (8 MB) | Shared archive daemon (SQLite WAL + FTS5 or PostgreSQL 16+), VPC `handle + password` auth, React 19 console, `/v1/*`, `/mcp`, `/readyz`, `/metrics`, `backup`/`restore` |

See [`docs/DESIGN.md`](docs/DESIGN.md) for architecture details and [`AGENT_GUIDE.md`](AGENT_GUIDE.md) for the coding-agent automation playbook.

## Protecting session data

Tapekeep redacts matching secrets before sending a session to the archive. Review exports
before sharing them. Prompts, file paths and snippets can still contain private information.
Use `.traceignore` to exclude sensitive folders.

Feedback is off by default. Run `tapekeep doctor` to diagnose local problems.
Send security reports privately to [contact@agentoss.org](mailto:contact@agentoss.org).
See the [security policy](SECURITY.md) for what to include.

## Estimated monthly cost

Running Tapekeep on your laptop requires no subscription. Your archive uses local disk space.
For a team deployment, budget for your server, storage and backups. Wait for the team
privacy fix before connecting any clients.

## Top gotchas

- **Repository selection for `watch`.** `tapekeep watch` skips untracked or non-allowlisted repos until you add them in `tapekeep init` (or opt in explicitly with `--all-repos` / `tapekeep up`), and always honors `.traceignore`.
- **Leave folders out with a `.traceignore`:** write it like a `.gitignore`, one rule per line: `secret`, `/clients/acme/`, or `*` for everything. A rule leaves out every chat that works in that folder or below it. Upper and lower case count as the same, `clients/acme` is found at any depth, and `!` brings nothing back.
  - The file counts in the chat's own folder and in every folder above it, also above the repo. If Tapekeep cannot read one, it saves nothing in that folder, and `tapekeep status` names the file.
  - A rule does not remove what is already saved. OpenTelemetry and `tapekeep ingest` do not follow these rules. `tapekeep status` says how many sessions are left out.
- **Sessions that change repos:** with an allowlist, Tapekeep saves a session only while it works in an allowed repo. What is done in a folder outside any repo is left out. The first time a session enters a repo that is not allowed, saving ends, even if it comes back later, because the answers can quote what was read there. `tapekeep status` names the repo and the command that allows it; then the rest is saved. Tapekeep goes by the folders the tool writes in its log: a command that reads another repo by its full path (`cat /other/repo/file`) leaves no such trace and is saved. Codex usually keeps the folder it was started in, so start it inside the repo.
- **Claude Code 30-day retention:** Claude Code purges local JSONL files under `~/.claude/projects/` after 30 days by default: run `tapekeep audit` to see what is about to expire before old sessions roll off disk.
- **Cursor live SQLite WAL:** Tapekeep reads Cursor's `state.vscdb` strictly via short `SQLITE_OPEN_READONLY` micro-batches (`<= 128` rows) to keep WAL checkpoints moving; never copy or lock `state.vscdb` with ad-hoc scripts.
- **Windsurf passive capture:** Windsurf keeps Cascade chats in `.pb` files, and their format is not documented. Tapekeep does not read them, and `discover` reports them as unsupported.
- **Off-loopback HTTPS enforcement:** Plain `http://` is permitted only on explicit loopback (`127.0.0.1`, `localhost`, `[::1]`). Remote VPC hosts require `https://` and fail closed otherwise.

## Feedback and bug reports

[Report a bug, request a feature or suggest a coding tool](https://github.com/AgentOSS-org/tapekeep/issues/new/choose).
Tell us what you tried and what happened. Use invented examples and leave out private session data.
[Report security problems privately](SECURITY.md).

**External code and documentation contributions are closed for now.** Please hold off on pull requests,
patches and implementation code in issues. We will announce when the
[Contributor License Agreement](CLA.md) is ready and contributions open.
See [how to give feedback](CONTRIBUTING.md).

## Updates

[Get release alerts](https://tapekeep.dev) or [register interest in managed hosting](https://tapekeep.dev/managed).

## License

Tapekeep is available under [Apache 2.0](LICENSE). See [notices](NOTICE) and [trademarks](TRADEMARKS.md).

Built and maintained by [agentoss.org](https://agentoss.org).
