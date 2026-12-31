# Tapekeep guide

[Quick start](../README.md) · [Search and export](#search-and-export) · [Signals](#preview-and-propose-signals) · [Supported tools](#supported-coding-tools) · [JSONL](#import-your-own-sessions) · [OpenTelemetry](#collect-opentelemetry) · [Build from source](#build-from-source)

## Excluding sessions

Run `tapekeep audit` to check local logs for possible secrets and expiring chats. This leaves the files in place and sends nothing to a server. On a fresh setup, `tapekeep up` starts importing existing sessions from all repositories, unless you [choose repositories](#choose-repositories) first.

### Skip folders

Before collecting sessions, create a `.traceignore` file. For example, add these lines to `~/.traceignore` to skip any folder named `secret` under your home directory and the folder `~/clients/acme`.

```gitignore
secret
/clients/acme/
```

- Tapekeep checks the session's working directory and every parent, including directories above the repository. A matching rule excludes the session. If a file is unreadable, Tapekeep skips that directory and reports the file in `tapekeep status`.
- Rules ignore case. Use `clients/acme` to match at any depth, `/clients/acme/` to start at the directory containing the file, or `*` to skip everything below it. A leading `!` cannot undo an exclusion.
- Rules leave existing archive entries in place. Explicit imports through `tapekeep ingest` and OpenTelemetry bypass `.traceignore`.

### Choose repositories

Use `tapekeep init --allow-repo github.com/acme/api` to collect only the repositories you name. Repeat `--allow-repo` for each one. The list applies to `tapekeep up`, `tapekeep watch` and `tapekeep ingest`. Use `tapekeep init --all-repos` to include all repositories. Folder exclusions still apply.

Without a list, `tapekeep up` collects every repository into the archive on this computer, and `tapekeep watch` collects none. `tapekeep up` shows which repositories it collects. A new list leaves existing archive entries in place.

With a repository list, Tapekeep skips work outside repositories. The first time a session enters an unlisted repository, collection stops for the rest of the session because later replies could quote private material. Run `tapekeep status` to see the repository and the command to allow it and resume collection.

Tapekeep relies on logged working directories. A command such as `cat /other/repo/file` can still appear in the archive when run from an allowed directory. Start Codex inside your project because it usually reports its starting directory.

## Running locally

Run `tapekeep setup` for a guided interactive setup screen (choose a local archive or team server, username/password, repository and extra Claude profile folders, port, background recording, and MCP client connections), or run `tapekeep up` to start straight away with defaults. Open the [console](http://127.0.0.1:7620/sessions) once started. Recent sessions appear first while older ones load. When the import is done, Tapekeep gives your prompt back and goes on recording in the background. `tapekeep down` stops the recording and the archive's server, and your archive stays.

On macOS, and on Linux with `systemd --user`, the archive and the recorder run as user services and start again at your next login. On Windows, in containers and wherever those services don't work, the recorder is a background process that writes to `watcher.log` in Tapekeep's state folder. After a restart of the computer, run `tapekeep up` again; it saves what was written in the meantime. `tapekeep status` says whether something records. While it records, `tapekeep watch` also tells your archive so once a minute, so that a team can [see who is recording](observability.md#see-who-is-recording).

`tapekeep up --once` imports once and starts no recorder. To record in an open window instead, run `tapekeep up --once` and then `tapekeep watch`. **Ctrl+C** stops it.

For scripts, `tapekeep up --json` and `tapekeep up --once --json` print one JSON object. On the first start it holds the new password under `sign_in`, so keep that output private.

For missing sessions, check `tapekeep status` for exclusions and run `tapekeep doctor` for diagnostics. If the shell cannot find `tapekeep` after installation, open a new terminal.

## Search and export

With the archive running, open a second terminal.

```sh
tapekeep search --harness claude-code --json
tapekeep failures --limit 10 --json
tapekeep export --format parquet --out ./traces.parquet
tapekeep export --format chat-openai --out - | jq .
```

You can search full prompts and replies. For tool output, search and Parquet include the first 512 characters for Claude Code and Codex and the first 2,048 for Cline. To see the rest, open the console or run `tapekeep show --raw`. JSONL and `raw-bundle` exports include the full saved output. Pass `--out -` to stream an export to stdout instead of writing a file.

Tapekeep redacts recognized secrets locally. On Unix, `tapekeep export --out` writes owner-only (`0600`) files. Review exports before sharing. Prompts, paths, code and unrecognized credentials can still be private.

### Connect an agent

For Claude Code, one command is enough while the archive is running:

```sh
claude mcp add --transport http --scope user tapekeep http://127.0.0.1:7620/mcp
```

`--scope user` makes it work in every folder. Without it, Claude Code saves the server only for the current folder.

Then choose `tapekeep` under `/mcp` in Claude Code, or run `claude mcp login tapekeep`. Your browser opens a Tapekeep page. Sign in with your console username and password, check the app's name and select **Approve**. If the browser is already signed in to the console, you only approve.

- **No token to paste:** Claude Code gets its own `mcp_read` token and keeps it. If you use several Claude setups, such as `claude-acc1` and `claude-acc2`, run the command in each. Each one gets its own token.
- **Team server:** use its address, such as `https://tapekeep.example.com/mcp`. Start `tapekeepd serve` with the same address in `--public-url`.
- **To end the access:** an owner or admin revokes the token in the console under Admin. The next request is refused. `claude mcp logout tapekeep` only makes Claude Code forget its token. The token stays valid on the server until it is revoked.
- **Other clients:** any MCP client with Streamable HTTP and OAuth sign-in (PKCE with S256, dynamic registration) can connect the same way.
- **"This server does not know the app":** registrations last 24 hours and end when the server restarts. Run `claude mcp logout tapekeep` and connect again. Tokens you already have keep working.

Follow the [agent guide](../AGENT_GUIDE.md) for setup with a token. To start the MCP bridge over standard input and output, use your local token.

```sh
tapekeep mcp --url http://127.0.0.1:7620 --token "$TAPEKEEP_TOKEN"
```

On a team server, an owner or admin makes the token in the console or with `tapekeepd token mint --scope <scope>`:

| Scope | What the token can do |
| --- | --- |
| `ingest` | Send sessions, validate rules and propose signals. It cannot read sessions or list proposals. |
| `read` | Read every session that the person may see: search, console data, MCP and exports. |
| `mcp_read`, `export` | The same as `read`. The name only says what you made the token for. |
| `admin` | The same as `read`. If the person is an owner or admin, the token can also make and revoke tokens and show the audit log. Owners and admins can also approve or dismiss signal proposals. |

The server also supports Streamable HTTP at `/mcp`. The tools are `search_traces`, `get_trace`, `top_failures`, `trace_stats`, `export_slice` and `send_feedback`. Feedback is off by default.

### Query the HTTP API

The server publishes its OpenAPI 3.1 schema at `/v1/openapi.json`. This example lists up to 20 sessions.

```sh
curl -H "Authorization: Bearer $TAPEKEEP_TOKEN" \
  -H "X-Tapekeep-Protocol: 1" \
  "http://127.0.0.1:7620/v1/sessions?limit=20"
```

## Preview and propose signals

A signal flags a session when it meets a rule. Run `tapekeep signals` to see saved rules and `tapekeep signals hits` to see what they found. To try a new rule, preview it on up to 200 recent sessions you can see. The archive saves neither the rule nor the matches.

```sh
tapekeep signals preview --kind event_match --event-kind tool_call \
  --tool '^bash$' --tool-status error --min-matches 2 --limit 50
tapekeep signals preview --kind trace_metric --metric cost_usd --op gt --value 2.5
tapekeep signals preview --rule-json '{"kind":"scope_drift","paths":"auth/|migrations/"}' --json
```

Use either `--kind` with the flags below or `--rule-json` with a JSON object. Both forms work for `preview` and `propose`. These checks run without an LLM.

| Kind | What to look for |
| --- | --- |
| `event_match` | Give at least one of `--event-kind` (repeatable), `--tool` (tool name regex), `--tool-status error\|ok` or `--pattern` (text or tool error regex). All supplied filters must match the same event. `--min-matches` defaults to 1 and accepts up to 1,000. |
| `trace_metric` | Give `--metric`, `--op` and `--value`. Narrow the search with `--repo-pattern` (regex) or `--harness` (exact name). |
| `retry_loop` | Repeated failures of the same tool. `--min-consecutive` defaults to 3 and accepts 2 through 1,000. |
| `cache_thrash` | High input usage with little reuse. `--min-input-tokens` defaults to 80000 and `--max-cache-ratio` to 0.25 (25%). |
| `secret_in_prompt` | Hidden secrets. `--min-redactions` defaults to 1. |
| `scope_drift` | A touched file path matches the regex in `--paths`. |
| `latency_spike` | Set `--max-ttft-ms` for time to first token, `--max-duration-ms` for total time, or both. Either limit can trigger a match. |

For `--event-kind`, choose `user_msg`, `assistant_msg`, `thinking`, `tool_call`, `tool_result`, `error`, `usage`, `system` or `summary`. Repeating the flag accepts any of the listed kinds. Regular expressions use Rust syntax and match case by default. Prefix a pattern with `(?i)` to ignore case.

For `--metric`, compare `cost_usd`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `tool_call_count`, `error_count` or `duration_ms` to a nonnegative number with `gt`, `gte`, `lt`, `lte`, `eq` or `neq`. Compare `primary_model` or `harness` to text with `eq`, `neq`, `contains` or `matches` (regex).

### Submit and review a proposal

Check the pending list for duplicates first. A proposal records your reason and a fresh preview count. It stays pending until an owner or admin reviews it.

```sh
tapekeep signals proposals
tapekeep signals propose --name costly-session --severity high \
  --rationale 'Review sessions that exceed our per-task budget' \
  --kind trace_metric --metric cost_usd --op gt --value 2.5
tapekeep signals proposals --status all --limit 20 --json
```

Add an optional `--description` and up to ten example session IDs with `--sample UID1 UID2`. Severity is `medium` by default, with `high` and `info` also available. Filter by `--status pending`, `approved`, `dismissed` or `all`. The list defaults to 50 pending proposals and accepts `--limit` from 1 to 200.

Review the proposed rule and samples in the JSON list, then use its `proposal_id` in one of these commands.

```sh
tapekeep signals approve sigp_01 --severity medium --disabled --note 'Pilot next week'
tapekeep signals dismiss sigp_02 --note 'Already covered by costly-session'
```

Approval creates a signal. Deterministic signals start enabled unless you pass `--disabled`. To change the proposal at approval time, pass `--name`, `--description`, `--severity` or a replacement `--rule-json`. Dismissal closes the proposal without creating a signal.

Previewing, proposing and listing proposals use `TAPEKEEP_READ_TOKEN`, then `TAPEKEEP_TOKEN`, then the saved read or login token. **An ingest token sees no sessions.** It can validate a rule and submit a proposal, but both preview counts stay at zero and the archive drops all sample session IDs. Set `TAPEKEEP_READ_TOKEN` to a read token to scan visible sessions or list proposals.

Approval and dismissal require an owner or admin credential from `TAPEKEEP_TOKEN` or a saved login. All five commands accept `--json`. Success prints the full server response to stdout. Errors go to stderr as JSON.

## Supported coding tools

Tapekeep reads local files from 12 harnesses. Fetching remote Amp threads requires permission. Use [JSONL](#import-your-own-sessions) or [OpenTelemetry](#collect-opentelemetry) to import sessions from another agent.

### Claude Code

`~/.claude/projects/<cwd>/*.jsonl` and `subagents/`

The reader counts repeated streaming usage once per `message.id`. Automatic context compression calls are absent from token and cost totals. Claude Code normally removes logs after 30 days. Run `tapekeep audit` to find sessions nearing expiry.

### OpenAI Codex CLI

`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`

Tapekeep calculates usage from differences between cumulative token totals. Versions up to 1.0.2 skip logs from Codex CLI 0.31 and earlier. Later versions read them from Codex 0.22 on; older logs name no folder, so [folder exclusions](#skip-folders) can't be checked and the chats are left out. `tapekeep status` counts them.

### Cursor and Grok Build desktop

`globalStorage/state.vscdb`

The desktop app kept the same chat folder after its rename. Tapekeep opens SQLite read-only and reads up to 128 rows at a time so checkpoints can proceed. It recovers after `VACUUM`. Avoid copying or locking this live database. Cursor sometimes omits token counts or reports the model as `default`.

### GitHub Copilot

- CLI logs live in `~/.copilot/session-state/*/events.jsonl`.
- VS Code stores chats in `workspaceStorage/*/chatSessions/*.{jsonl,json}` and recent subagent transcripts in `workspaceStorage/*/GitHub.copilot-chat/transcripts/*.jsonl`.

Tapekeep replays changes to recover replies, tool results, exit codes and tokens. VS Code classic chat keeps input tokens only for the last request per prompt, so the total can be low. Default mode keeps full counts. VS Code omits subagent token counts and retains transcripts of intermediate replies for about 20 recent chats per workspace.

### OpenCode

Tapekeep reads changes from `opencode.db` using a read-only SQLite connection.

### Gemini CLI

`~/.gemini/tmp/<hash>/chats/session-*.{jsonl,json}`

Tapekeep records new messages when a file changes. It also checks the folder in `GEMINI_CLI_HOME` and the macOS sandbox at `~/.cache/.gemini`.

### Cline, Roo Code and Kilo Code

Tapekeep reads current and legacy tasks in `~/.cline/data/sessions/*` and `{claude-dev,roo-cline,kilo-code}/tasks/*`, plus Kilo CLI's `kilo.db`.

### Pi Coding Agent

`~/.pi/agent/sessions/--<path>--/*.jsonl`

Tapekeep uses `parentId` to keep track of forks.

### Amp

`tapekeep up` asks once before using your signed-in `amp threads export` to fetch threads created on this computer. If you agree, Tapekeep fetches at startup and then every five minutes when there are changes. Switch this on or off with `tapekeep amp on` or `tapekeep amp off`. Tapekeep reads older local files at `~/.local/share/amp/threads/T-*.json` without that network permission.

### Goose

Tapekeep reads `~/.local/share/goose/sessions/sessions.db` in small, read-only batches and follows older `*.jsonl` files.

### Grok in the terminal

- Grok 1 writes `~/.grok/sessions/<folder>/<id>/updates.jsonl`.
- Grok 2 writes `~/.grok/agent-host/sessions/<id>/session.sqlite`.

Tapekeep reads prompts, replies, thinking, tool results, exit codes and tokens per prompt. It links helpers to their parent chats, saves copied fork history once and keeps a Grok 1 chat continued in Grok 2 together.

### Antigravity

`~/.gemini/antigravity{-cli,}/brain/<id>/.system_generated/logs/transcript_full.jsonl`

Tapekeep reads the working directory, title and parent from `conversations/<id>.db` and `conversation_summaries.db`. A `/fork` transcript begins at the fork. Earlier messages remain in the original chat and the two chats stay separate.

### Unsupported tools

Windsurf stores Cascade chats in `~/.codeium/windsurf/cascade/*.pb`. Tapekeep cannot read that format. `tapekeep discover` reports it as unsupported.

## Import your own sessions

Save the messages from your agent or script as JSON Lines in `sessions.jsonl`. This sample shows a user prompt, a tool call and the tool's reply.

```jsonl
{"session_id":"run-42","timestamp":"2026-12-20T10:00:00Z","repo_slug":"github.com/acme/api","role":"user","content":"Fix the parser"}
{"session_id":"run-42","timestamp":"2026-12-20T10:00:05Z","role":"assistant","model":"my-model","content":"Looking.","tool_calls":[{"id":"c1","name":"Read","input":{"path":"src/parser.rs"}}],"usage":{"input_tokens":900,"output_tokens":40}}
{"session_id":"run-42","timestamp":"2026-12-20T10:00:06Z","role":"tool","tool_call_id":"c1","name":"Read","content":"fn parse() {}"}
```

With the archive running, import the file.

```bash
tapekeep ingest --flush < sessions.jsonl
```

| Field | Meaning |
|---|---|
| `session_id` | Lines with the same ID form one session. |
| `timestamp` | RFC 3339 or a Unix timestamp. Without a zone it is read as UTC. |
| `role`, `content` | `user`, `assistant`, `tool` or `system`, and the text (or a list of OpenAI or Anthropic content blocks). |
| `repo_slug` | `host/owner/name` or the remote's URL. With an allowlist, sessions that name no allowed repo are held back. |
| `model`, `title`, `git_branch` | Optional. The title is otherwise the first prompt. |
| `usage` | Optional. `input_tokens`, `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`. OpenAI's names work too. |
| `tool_calls` | Optional, on an assistant line. Include `id`, `name`, `input` (or OpenAI's `function`). |
| `tool_call_id`, `name`, `is_error`, `exit_code` | On a tool line, specify which call it answers, the tool, and whether it failed. |
| `id` | Optional. Tells two otherwise identical lines apart. An `id` alone doesn't make two lines the same. |

**Give each line a `timestamp` or an `id`.** Without either, each import stores the line again. When you import a growing file, Tapekeep compares all fields, ignoring field order and formatting. It preserves identical lines that occur twice in the same file.

The maximum line size is 3 MiB. If a line cannot be read or holds no message, the command reports its number and exits with an error.

## Collect OpenTelemetry

For nested application spans, read-only queries and CI checks, see [Observability and evaluations](observability.md).

For Claude Code, Codex and Gemini CLI, local logs contain more detail than telemetry. Use telemetry when logs are unavailable, for example with `claude -p --no-session-persistence`.

Run a local OTLP listener for logs and traces.

```bash
tapekeep watch --otlp-listen 127.0.0.1:4318
```

Keep the listener running. It works alongside `tapekeep up`, which goes on recording in the background. If the port is busy, the command exits.

The listener accepts protobuf or JSON over HTTP, with optional gzip compression. It discards metrics and does not support gRPC.

### Claude Code telemetry

The final four settings enable collection of prompts, replies, tool input and the repository. Consider what those messages may contain before enabling them.

```bash
export CLAUDE_CODE_ENABLE_TELEMETRY=1
export OTEL_LOGS_EXPORTER=otlp
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_LOG_USER_PROMPTS=1
export OTEL_LOG_ASSISTANT_RESPONSES=1
export OTEL_LOG_TOOL_DETAILS=1
export OTEL_METRICS_INCLUDE_REPOSITORY=1
```

### Codex

In `~/.codex/config.toml`, configure the log exporter.

```toml
[otel]
log_user_prompt = true
exporter = { otlp-http = { endpoint = "http://127.0.0.1:4318/v1/logs", protocol = "binary" } }
```

### Gemini CLI telemetry

Add the telemetry settings to `~/.gemini/settings.json`.

```json
{
  "telemetry": {
    "enabled": true,
    "target": "local",
    "otlpProtocol": "http",
    "otlpEndpoint": "http://127.0.0.1:4318",
    "logPrompts": true
  }
}
```

### What reaches the archive

- Claude Code and Gemini CLI omit tool output. Codex omits replies. Gemini CLI also omits command failure status.
- Codex and Gemini CLI omit the repository. To supply it, set `OTEL_RESOURCE_ATTRIBUTES=vcs.repository.url.full=https://github.com/acme/api`. With an allowlist, Tapekeep holds back sessions that lack an allowed repository.
- For other agents, send the [standard GenAI fields](https://github.com/open-telemetry/semantic-conventions-genai) such as `gen_ai.input.messages`, `gen_ai.output.messages`, `gen_ai.usage.*` and `gen_ai.tool.*`. Set `gen_ai.conversation.id` to group traces into one session. Otherwise each trace becomes a session.
- Some libraries require explicit permission to capture message text. For OpenAI's Python instrumentation the setting is `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT`. Check the receiver's response for discarded data.

### Ordering and duplicates

When Tapekeep finds a local log first, it skips telemetry for that session. When telemetry arrives first, it continues using telemetry and lists the session under **Logs Not Read** in `tapekeep status`.

Tapekeep stores a repeated batch once. If a model call repeats the whole conversation, Tapekeep adds messages after the last reply and fills gaps in earlier history.

Imports and telemetry appear in arrival order. Out-of-order events can duplicate tool results. An agent and its model can also report the same prompt twice if their events lack a common identifier. Initial messages can repeat when the sender replays individual log events and a request ends before the first reply or contains only one message.

## Build from source

Install the [pinned Rust toolchain](../rust-toolchain.toml) with [rustup](https://rustup.rs/). Run the following commands in a Unix shell. The final command starts the sample archive. To run other commands from this checkout, use `./target/release/tapekeep` in place of `tapekeep`.

```sh
git clone https://github.com/AgentOSS-org/tapekeep.git
cd tapekeep
cargo build --release --locked -p tapekeep-cli --bin tapekeep \
  -p tapekeep-server --bin tapekeepd
./target/release/tapekeep demo
```

## How the archive works

`tapekeep` collects and redacts sessions, queues them locally when offline and sends them to `tapekeepd`. The server listens on `127.0.0.1:7620` by default and stores sessions in SQLite or PostgreSQL. Only explicit loopback addresses (`127.0.0.1`, `localhost` and `[::1]`) accept HTTP. Remote hosts require HTTPS.

See the [architecture](DESIGN.md) and the [agent guide](../AGENT_GUIDE.md). Use invented examples when you [report a bug](../CONTRIBUTING.md). [Report security issues privately](../SECURITY.md).
