mod amp;
mod audit;
mod background;
mod before_sending;
mod closed_logs;
mod collect;
mod first_run;
mod heartbeat;
mod hello;
mod joining;
mod json_import;
mod keyboard;
mod local_server;
mod mcp_config;
mod moment;
mod older_chats;
mod onboarding;
mod open;
mod otlp_rx;
mod otlp_wire;
mod own_password;
mod own_server;
mod quoting;
mod save_changes;
mod self_update;
mod service_manager;
mod setup_wizard;
mod tables;
mod tui;
mod uninstall;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use amp::AmpServer;
use anyhow::{Context, Result, bail};
use background::Recorder;
use before_sending::{ReposToSend, Sending};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use closed_logs::ClosedLogs;
use collect::{
    ClosedFolder, Collected, Collecting, LeftOut, Progress, address_waiting, describe_stops,
    load_allowlist_stops, load_amp_status, load_closed_folders, load_last_poll_errors,
    load_left_out, load_without_folder, logs_to_read, missing_from_archive, printable, server_id,
    still_being_written, upload_waiting,
};
use http_body_util::BodyExt;
use joining::{OldArchive, command_to_leave, may_leave_team, usual_archive, what_goes_to};
use local_server::{
    DEFAULT_PORT, INSTALL, Places, ServiceStart, Start, UP, moved, needs_enable_to_move, restarted,
    service_starts, stop_server_of,
};
use mcp_config::{McpClient, McpEntry, TokenSource, Written, same_server};
use older_chats::OlderChats;
use onboarding::{
    CliError, DEFAULT_FEEDBACK_URL, build_redacted_feedback, render_completions,
    run_stdio_mcp_bridge, submit_feedback,
};
use own_password::Choice;
use own_server::{NotOurs, proven_url};
use quoting::{plist_string, systemd_program, systemd_refuses, systemd_word};
pub(crate) use reqwest::{Body, Client, Response as HttpResponse, header::HeaderMap, redirect};
use save_changes::{READ_WAIT, SAVE_WAIT, Server, is_in_use, save_changes, while_in_use};
use serde::{Deserialize, Serialize};
use tables::{Window, clean, for_reader};
use tapekeep_harnesses::{
    AdapterTier, DiscoveryConfig, HarnessInventoryItem, adapter_for, discover_all,
    inspect_harness_inventory, json_lines::JsonLines,
};
use tapekeep_redact::{
    REDACTOR_VERSION, RedactionPolicy, Redactor, TraceIgnore, load_or_create_placeholder_key,
};
use tapekeep_schema::own_server::{STARTED_BY, StartedBy};
use tapekeep_schema::{
    ApiErrorEnvelope, DAMAGED_ENTRIES_HEADER, E_AUTH_REQUIRED, E_DAMAGED_ENTRIES,
    E_FEEDBACK_DISABLED, E_FORBIDDEN, E_INTERNAL, E_INVALID_INPUT, E_NOT_FOUND,
    E_PROTOCOL_MISMATCH, E_SERVER_UNREACHABLE, E_USAGE, FeedbackCategory, HarnessKind,
    PROTOCOL_HEADER, PROTOCOL_VERSION, new_ulid,
};
use tapekeep_spool::{Collector, Limits, OverflowPolicy, Queue, QueueStatus};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use url::Url;

// why: std's println! panics when the reader closes the pipe, as in `tapekeep preview | head`
macro_rules! println {
    ($($arg:tt)*) => { note_print(&writeln!(io::stdout(), $($arg)*)) };
}
macro_rules! print {
    ($($arg:tt)*) => { note_print(&write!(io::stdout(), $($arg)*)) };
}

mod v2_obs;

fn print_failed(written: &io::Result<()>) -> Option<&io::Error> {
    written
        .as_ref()
        .err()
        .filter(|err| err.kind() != io::ErrorKind::BrokenPipe)
}

static OUTPUT_LOST: AtomicBool = AtomicBool::new(false);

fn note_print(written: &io::Result<()>) {
    if let Some(err) = print_failed(written)
        && !OUTPUT_LOST.swap(true, Ordering::Relaxed)
    {
        eprintln!("error [{E_INTERNAL}]: could not write the output: {err}");
    }
}

const NO_WINDOWS_SERVICE: &str = "Tapekeep cannot install a background service on Windows yet. For an archive on this computer, `tapekeep up` records in the background without one. For a team server, run `tapekeep watch` and keep that window open.";

const EVERY_SECS: u64 = 5;

const NO_REPO_CHOSEN: &str = "No repo is sent to this server yet. Choose with `tapekeep init --allow-repo <github.com/owner/repo>` or `tapekeep init --all-repos`.";

const NAMESPACE: &str = "Part of the ids of your chats. If you change it, chats that the archive already has can appear a second time [without this option it stays as it is: `local` for your own archive, `default` for a team]";
const WHEN_IT_IS_READ: &str = "A running Tapekeep takes it over within seconds, or as soon as the import it is busy with has ended.";

const HARNESS_HINT: &str = "Use one of: claude-code, codex, cursor, copilot, gemini-cli, opencode, cline, pi, amp, goose, grok, antigravity, aider.";

const MAX_SEARCH_LIST_LIMIT: u32 = 5000;

const ROOT_HELP_TEMPLATE: &str = "\
{about-with-newline}
{usage-heading} {usage}

Get Started:
  setup      Guided setup: archive, login, capture, and AI clients
  up         Start local archive and record in the background
  down       Stop local archive and background recorder
  audit      Check expiring chats, secrets, and cache savings (read-only)

Manage:
  search     Search archived sessions (also: show, sql, signals, eval, export)
  connect    Connect to a team server (also: harnesses, mcp)
  status     Show archive health and queue (also: doctor)
  update     Install the newest signed release and restart Tapekeep

Options: -h, --help  |  -V, --version  |  --json  |  --url <URL>  |  --token <TOKEN>
Run `tapekeep help --all` for all 34 commands, full options, and examples.
";

const ROOT_ALL_HELP_TEMPLATE: &str = "\
{about-with-newline}
{usage-heading} {usage}

Start here:
  setup        Guided interactive setup TUI: archive, login, capture, and AI clients
  up           Start your local archive, import sessions, and record in the background
  down         Stop the local archive, background recorder, and user services
  audit        Local read-only report: expiring chats, cache savings, secrets, failures

Every day:
  search       Search archived sessions
  show         Inspect one archived session turn by turn
  sql          Query archive views with read-only SQL
  signals      Preview rules, review proposals, inspect hits and backfill sessions
  eval         Run a local evaluator or compare two archived runs
  export       Export sessions (jsonl, parquet, chat-openai, chat-anthropic, eval-cases, raw-bundle)

Connect & fix:
  connect      Connect this machine to a shared team server
  harnesses    List supported coding tools or add custom profile folders
  mcp          Run stdio MCP bridge or write harness MCP config (`mcp config`)
  status       Show spool queue, checkpoints, and server health
  doctor       Run redacted local and remote diagnostic checks
  update       Install the newest signed release and restart Tapekeep

More commands:
  demo         Try an ephemeral seeded archive on loopback (cleaned up on exit)
  hello        Interactive overview card of your local AI sessions
  dataset      Manage evaluation datasets and promote archived traces
  score        Record a score for a session or span
  failures     List top recurring tool failures
  stats        Show aggregate archive statistics
  login        Update server URL and scoped ingest/read tokens
  ingest       Import sessions from your own agent via JSONL or OpenTelemetry on stdin
  watch        Watch and upload sessions in the foreground
  uninstall    Remove binaries, completions, and services (keeps data unless --purge-data)
  discover     Scan read-only for local AI coding harnesses without uploading anything
  preview      Dry-run the client-side secret redactor on local traces (zero network)
  init         Initialize explicit local opt-in config (repos, harnesses, server URL, token)
  service      Manage user-level background service (systemd --user / launchd)
  amp          Get your Amp chats with your own amp program, or stop getting them
  completions  Generate shell completion scripts (bash, zsh, fish)
  feedback     Opt-in client-side bug or UX feedback reporting (off by default)
  help         Print this message or the help of the given subcommand(s)

Options:
{options}{after-help}
";

#[derive(Parser)]
#[command(
    name = "tapekeep",
    version,
    about = "Keep and search your AI coding sessions locally or on a team server",
    help_template = ROOT_HELP_TEMPLATE,
    after_help = "Examples:\n  tapekeep audit --share\n  tapekeep up\n  tapekeep connect --url https://traces.example.com --token tk_ing_... --read-token tk_rd_...\n  tapekeep harnesses add claude-code ~/claude-work\n  tapekeep mcp config --client claude-code"
)]
struct Cli {
    #[arg(
        long,
        global = true,
        help = "Override Tapekeep server URL (HTTPS mandatory off loopback)"
    )]
    url: Option<String>,

    #[arg(
        long,
        env = "TAPEKEEP_TOKEN",
        hide_env_values = true,
        global = true,
        help = "Override scoped bearer token (tk_ing_... / tk_rd_... / tk_mcp_... / tk_exp_... / tk_adm_...)"
    )]
    token: Option<String>,

    #[arg(
        long,
        global = true,
        help = "Override local state directory (default: ~/.local/state/tapekeep)"
    )]
    state_dir: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        help = "Override local config directory (default: ~/.config/tapekeep)"
    )]
    config_dir: Option<PathBuf>,

    #[arg(
        long = "claude-dir",
        global = true,
        help = "Additional Claude Code profile directory (repeatable, e.g. --claude-dir ~/claude-work)"
    )]
    claude_dir: Vec<PathBuf>,

    #[arg(
        long = "harness-dir",
        global = true,
        help = "Additional harness directory as HARNESS=PATH (repeatable, e.g. --harness-dir codex=~/codex-work)"
    )]
    harness_dir: Vec<String>,

    #[arg(
        long,
        global = true,
        help = "Emit machine-readable JSON output (errors write JSON envelope to stderr)"
    )]
    json: bool,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Observability(v2_obs::Commands),
    #[command(
        about = "Interactive setup TUI: configure local archive or team server, login, capture, and MCP clients"
    )]
    Setup(setup_wizard::SetupOptions),
    #[command(
        about = "Interactive overview of your local AI coding sessions with a shareable card"
    )]
    Hello {
        #[arg(long, value_name = "UNIX_MILLISECONDS", hide = true)]
        installed_at: Option<u64>,
        #[arg(
            long,
            value_name = "FILE",
            help = "Write the card as a PNG and exit without a show"
        )]
        save: Option<PathBuf>,
    },
    #[command(about = "Scan read-only for local AI coding harnesses without uploading anything")]
    Discover {
        #[arg(
            long,
            help = "Explicit workspace root(s) to scan for repo-local session logs"
        )]
        workspace: Vec<PathBuf>,
    },
    #[command(
        about = "100% local read-only audit: expiring Claude Code files, token and cache forensics, plaintext secret exposure, and top failures"
    )]
    Audit {
        #[arg(
            long,
            help = "Print a compact, path-free summary card safe to screenshot or paste on X/HN"
        )]
        share: bool,
        #[arg(
            long,
            help = "Explicit workspace root(s) to scan for repo-local session logs"
        )]
        workspace: Vec<PathBuf>,
        #[arg(
            long,
            default_value_t = 7,
            help = "Warn about Claude Code sessions expiring within this many days"
        )]
        expiring_within_days: u64,
        #[arg(
            long,
            help = "Claude Code cleanupPeriodDays retention threshold (default: what your Claude Code settings say, or 30)"
        )]
        claude_retention_days: Option<u64>,
    },
    #[command(
        about = "List supported harnesses and standard paths, or add/remove custom profile folders (interactive when called with `add`)"
    )]
    Harnesses {
        #[command(subcommand)]
        action: Option<HarnessesAction>,
    },
    #[command(
        about = "Get your Amp chats from Amp's server with your own amp program, or stop getting them"
    )]
    Amp {
        #[arg(help = "on or off", value_parser = ["on", "off"])]
        switch: String,
    },
    #[command(
        about = "Dry-run the client-side secret redactor on local traces (zero network, zero checkpoints)"
    )]
    Preview {
        #[arg(long, help = "Restrict preview to one harness slug")]
        harness: Option<String>,
        #[arg(long, default_value_t = 5, help = "Maximum source files to preview")]
        limit: usize,
        #[arg(
            long,
            help = "Explicit workspace root(s) to scan for repo-local session logs"
        )]
        workspace: Vec<PathBuf>,
    },
    #[command(
        about = "Initialize explicit local opt-in config (repos, harnesses, server URL, token)"
    )]
    Init {
        #[arg(
            long,
            help = "Opt in to capturing all discovered repos (still respects .traceignore)"
        )]
        all_repos: bool,
        #[arg(
            long,
            help = "Explicit repo slug allowlist (repeatable, e.g. --allow-repo github.com/acme/api)"
        )]
        allow_repo: Vec<String>,
        #[arg(
            long,
            help = "Explicit workspace root(s) to scan for repo-local session logs"
        )]
        workspace: Vec<PathBuf>,
        #[arg(long, help = NAMESPACE)]
        namespace: Option<String>,
    },
    #[command(
        about = "One-command team onboarding: verify server and token, backfill discovered harnesses, and enable background watcher"
    )]
    Connect {
        #[command(flatten)]
        repos: ReposToSend,
        #[arg(
            long,
            help = "Explicit workspace root(s) to scan for repo-local session logs"
        )]
        workspace: Vec<PathBuf>,
        #[arg(long, help = NAMESPACE)]
        namespace: Option<String>,
        #[arg(
            long,
            help = "Skip installing and enabling the background user service (systemd --user / launchd)"
        )]
        no_service: bool,
        #[arg(
            long,
            help = "Read token (tk_rd_...) for search, show, export and MCP, saved next to the upload token"
        )]
        read_token: Option<String>,
    },
    #[command(
        about = "Watch local harnesses incrementally, redact on client, spool offline, and upload idempotently"
    )]
    Watch {
        #[arg(long, help = "Run a single discovery + poll + drain cycle and exit")]
        once: bool,
        #[arg(long, default_value_t = EVERY_SECS, help = "Poll interval in seconds")]
        interval_secs: u64,
        #[arg(
            long,
            default_value_t = 512,
            help = "Maximum offline disk spool size in MiB (default 512)"
        )]
        max_spool_mb: u64,
        #[arg(
            long,
            default_value = "backpressure-pause",
            help = "Spool overflow behavior: backpressure-pause (default) or drop-oldest"
        )]
        overflow: String,
        #[arg(
            long,
            help = "Capture all discovered harnesses even without prior `tapekeep init` allowlist"
        )]
        all_repos: bool,
        #[arg(
            long,
            help = "Explicit workspace root(s) to scan for repo-local session logs"
        )]
        workspace: Vec<PathBuf>,
        #[arg(
            long,
            help = "Also take OpenTelemetry over HTTP on this loopback address while this command runs (e.g. 127.0.0.1:4318)"
        )]
        otlp_listen: Option<SocketAddr>,
    },
    #[command(
        about = "One-command solo local archive: bootstrap tapekeepd on loopback, backfill all discovered harnesses, and go on recording in the background"
    )]
    Up {
        #[arg(
            long,
            help = "Loopback TCP port for local tapekeepd (default: the port it used last, or 7620)"
        )]
        port: Option<u16>,
        #[arg(
            long,
            help = "SQLite WAL database path (default <state_dir>/local-archive.db)"
        )]
        db: Option<PathBuf>,
        #[arg(
            long,
            help = "Explicit path to tapekeepd binary (defaults to sibling of tapekeep or PATH)"
        )]
        tapekeepd: Option<PathBuf>,
        #[arg(
            long,
            help = "Local operator handle for console login (default: made from your user name, or local)"
        )]
        handle: Option<String>,
        #[arg(
            long,
            help = "Explicit workspace root(s) to scan for repo-local session logs"
        )]
        workspace: Vec<PathBuf>,
        #[arg(long, default_value_t = EVERY_SECS, help = "Poll interval in seconds")]
        interval_secs: u64,
        #[arg(
            long,
            help = "Start the local archive server, import existing sessions once, and exit without a background recorder (tapekeepd stays running until `tapekeep down`)"
        )]
        once: bool,
        #[arg(
            long,
            help = "Do not open the web page in the browser at the first start"
        )]
        no_open: bool,
        #[arg(
            long,
            help = "Stop sending to your team's server without asking, if `tapekeep connect` has set one"
        )]
        leave_team: bool,
    },
    #[command(
        about = "Stop the local tapekeepd archive daemon, the background recorder and any running Tapekeep user services"
    )]
    Down,
    #[command(
        about = "Launch an ephemeral seeded demo archive via tapekeepd demo (cleaned up on exit)"
    )]
    Demo {
        #[arg(
            long,
            help = "Loopback TCP port for ephemeral tapekeepd demo (default: 7620, or an open loopback port if 7620 is busy)"
        )]
        port: Option<u16>,
        #[arg(
            long,
            help = "Explicit path to tapekeepd binary (defaults to sibling of tapekeep or PATH)"
        )]
        tapekeepd: Option<PathBuf>,
    },
    #[command(about = "Manage user-level background service (systemd --user / launchd)")]
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    #[command(
        about = "Import sessions from your own agent: one JSON message per line on stdin",
        after_help = "Example line:\n  {\"session_id\":\"run-42\",\"timestamp\":\"2026-12-20T10:00:00Z\",\"role\":\"user\",\"content\":\"Fix the parser\"}\n\nAll fields: \"Import your own sessions\" in docs/guide.md, https://github.com/AgentOSS-org/tapekeep/blob/main/docs/guide.md#import-your-own-sessions"
    )]
    Ingest {
        #[arg(long, default_value = "jsonl", help = "Input format: jsonl or otel")]
        format: String,
        #[arg(long, help = "Immediately drain spooled chunks to configured server")]
        flush: bool,
        #[arg(long, help = "Import every session, whatever its repo")]
        all_repos: bool,
    },
    #[command(about = "Show local spool queue depth, checkpoints, and remote server health")]
    Status,
    #[command(
        about = "Update stored server URL and scoped ingest/read token(s), then resume auth-paused spool chunks"
    )]
    Login {
        #[arg(
            long,
            help = "Scoped read/export/MCP token (tk_rd_..., tk_exp_..., tk_mcp_...) stored alongside your ingest token"
        )]
        read_token: Option<String>,
        #[arg(
            long,
            help = "Save the token without asking the server first whether it accepts it"
        )]
        force: bool,
        #[command(flatten)]
        repos: ReposToSend,
    },
    #[command(
        about = "Search archived sessions on tapekeepd",
        after_help = "Search covers everything that you and the agent wrote. Of a tool's output it covers only the first 512 characters for Claude Code and Codex, and the first 2,048 for Cline; the whole output is saved, and the console and `tapekeep show --raw` show it."
    )]
    Search {
        #[arg(help = "Words to search for", conflicts_with = "query")]
        words: Vec<String>,
        #[arg(
            long,
            help = "Full-text search query (same as giving the words directly)"
        )]
        query: Option<String>,
        #[arg(long, help = "Filter by harness slug")]
        harness: Option<String>,
        #[arg(long, help = "Filter by repository slug")]
        repo: Option<String>,
        #[arg(long, help = "Only include sessions with tool errors")]
        has_error: bool,
        #[arg(long, default_value_t = 20, help = "Maximum sessions to return")]
        limit: u32,
    },
    #[command(about = "Inspect one archived session from tapekeepd")]
    Show {
        #[arg(help = "Session UID from `tapekeep search`")]
        session_uid: String,
        #[arg(long, help = "Include verbatim post-redaction raw JSON payloads")]
        raw: bool,
        #[arg(
            long,
            help = "Include empty records and every sub-agent, which are hidden by default"
        )]
        all: bool,
    },
    #[command(about = "List top recurring tool failures from tapekeepd")]
    Failures {
        #[arg(long, help = "Filter by repository slug")]
        repo: Option<String>,
        #[arg(long, help = "Filter by harness slug")]
        harness: Option<String>,
        #[arg(long, default_value_t = 20, help = "Maximum failure groups to return")]
        limit: u32,
    },
    #[command(about = "Show aggregate archive statistics from tapekeepd")]
    Stats,
    #[command(
        about = "Export archived slices (jsonl, parquet, chat-openai, chat-anthropic, eval-cases, raw-bundle)"
    )]
    Export {
        #[arg(
            long,
            default_value = "jsonl",
            help = "Export format: jsonl, parquet, chat-openai, chat-anthropic, eval-cases, raw-bundle. In parquet a long tool output is cut short; jsonl and raw-bundle hold all of it"
        )]
        format: String,
        #[arg(long, help = "Filter by repository slug")]
        repo: Option<String>,
        #[arg(long, help = "Filter by harness slug")]
        harness: Option<String>,
        #[arg(long, help = "Only export sessions containing tool errors")]
        has_error: bool,
        #[arg(long, help = "Destination output path (use '-' to write to stdout)")]
        out: PathBuf,
    },
    #[command(
        about = "Stdio MCP bridge (default) or generate coding-harness MCP client config (`mcp config`)"
    )]
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    #[command(about = "Opt-in client-side bug or UX feedback reporting (strictly OFF by default)")]
    Feedback {
        #[command(subcommand)]
        action: FeedbackAction,
    },
    #[command(about = "Run secret-redacted local and remote diagnostic checks")]
    Doctor {
        #[arg(long, help = "Emit a paste-ready redacted diagnostic bundle")]
        bundle: bool,
    },
    #[command(about = "Generate shell completion scripts (bash, zsh, fish)")]
    Completions {
        #[arg(help = "Target shell: bash, zsh, or fish")]
        shell: String,
    },
    #[command(
        about = "Install the newest signed release and restart the local archive (looks only when you run it, or once a day after --auto on)"
    )]
    Update {
        #[arg(long, help = "Only say whether there is a newer version")]
        check: bool,
        #[arg(
            long,
            value_name = "on|off",
            conflicts_with = "check",
            help = "Let the background service look once a day and update by itself (default: off)"
        )]
        auto: Option<self_update::Auto>,
        #[arg(long, hide = true)]
        in_service: bool,
    },
    #[command(
        about = "Remove installed binaries, completions, and service units (preserves archive data unless --purge-data)"
    )]
    Uninstall {
        #[arg(long, help = "Also remove local config and state directories")]
        purge_data: bool,
        #[arg(long, help = "Print files that would be removed without deleting them")]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum HarnessesAction {
    #[command(
        about = "List all supported harnesses, standard default locations, and custom folders"
    )]
    List,
    #[command(
        about = "Add one or more custom harness directories (interactive wizard when run without arguments)"
    )]
    Add {
        #[arg(
            help = "Harness slug (claude-code, codex, cursor, copilot, gemini-cli, opencode, cline, pi, amp, goose, grok, antigravity)"
        )]
        harness: Option<String>,
        #[arg(
            value_name = "PATH",
            help = "Directory path(s) to add (e.g. ~/claude-work)"
        )]
        paths: Vec<PathBuf>,
    },
    #[command(about = "Remove a custom harness directory from config.toml")]
    Remove {
        #[arg(help = "Harness slug")]
        harness: String,
        #[arg(help = "Directory path to remove")]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum McpAction {
    #[command(about = "Print or atomically merge MCP client configuration for a coding harness")]
    Config {
        #[arg(
            long,
            help = "Target harness: claude-code, codex, cursor, opencode, gemini-cli, or antigravity"
        )]
        client: String,
        #[arg(
            long,
            help = "Tapekeep server URL to embed (defaults to saved config or http://127.0.0.1:7620)"
        )]
        url: Option<String>,
        #[arg(
            long,
            help = "Read the token from this environment variable instead of the one `tapekeep login` saved"
        )]
        token_env: Option<String>,
        #[arg(
            long,
            help = "Atomically merge into the harness config file (keeping a backup of the original)"
        )]
        write: bool,
    },
}

#[derive(Subcommand)]
enum FeedbackAction {
    #[command(about = "Explicitly opt in to client-side redacted feedback reporting")]
    Enable,
    #[command(about = "Disable client-side feedback reporting (default state)")]
    Disable,
    #[command(about = "Show whether client-side feedback reporting is enabled")]
    Status,
    #[command(about = "Redacted feedback report preview (--dry-run) or PoW submission (--send)")]
    Send {
        #[arg(
            long,
            default_value = "bug",
            help = "Category: bug, ux, docs, perf, security, or other"
        )]
        category: String,
        #[arg(long, help = "Short plain-English summary")]
        summary: String,
        #[arg(long, default_value = "", help = "Optional reproduction steps")]
        repro: String,
        #[arg(long, help = "Optional structured E_... error codes observed")]
        error_code: Vec<String>,
        #[arg(
            long,
            help = "Preview the redacted JSON payload locally without sending"
        )]
        dry_run: bool,
        #[arg(long, help = "Explicitly confirm sending after reviewing the payload")]
        send: bool,
        #[arg(
            long,
            help = "Override feedback intake URL (HTTPS mandatory off loopback)"
        )]
        feedback_url: Option<String>,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    #[command(
        about = "Print or install user service unit(s) (systemd --user on Linux, launchd plist on macOS)"
    )]
    Install {
        #[arg(long, help = "Print the unit file(s) without installing them")]
        dry_run: bool,
        #[arg(
            long,
            help = "Immediately enable and start the installed user service(s) via systemctl --user / launchctl"
        )]
        enable: bool,
        #[arg(
            long,
            help = "Also install a loopback tapekeepd user service alongside tapekeep-watch"
        )]
        with_local_daemon: bool,
        #[arg(
            long,
            help = "Loopback TCP port for local tapekeepd service (when --with-local-daemon; default: the port it used last, or 7620)"
        )]
        port: Option<u16>,
        #[arg(
            long,
            help = "SQLite WAL database path for local tapekeepd service (default <state_dir>/local-archive.db)"
        )]
        db: Option<PathBuf>,
        #[arg(
            long,
            help = "Explicit path to tapekeepd binary (defaults to sibling of tapekeep or PATH)"
        )]
        tapekeepd: Option<PathBuf>,
    },
    #[command(about = "Stop, disable, and remove installed user service units")]
    Uninstall,
    #[command(about = "Print local spool, user service, and adapter health summary")]
    Status,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClientConfig {
    client_id: String,
    host_label: String,
    namespace: String,
    server_url: Option<String>,
    token: Option<String>,
    #[serde(default)]
    read_token: Option<String>,
    #[serde(default)]
    local_archive: Option<PathBuf>,
    #[serde(default)]
    older_archive: Option<PathBuf>,
    #[serde(default)]
    older_port: Option<u16>,
    #[serde(default)]
    send_from: Option<DateTime<Utc>>,
    capture_all_repos: bool,
    allowed_repos: Vec<String>,
    #[serde(default)]
    workspace_roots: Vec<PathBuf>,
    #[serde(default)]
    harness_dirs: BTreeMap<String, Vec<PathBuf>>,
    #[serde(default)]
    feedback_enabled: bool,
    #[serde(default)]
    feedback_url: Option<String>,
    #[serde(default)]
    auto_update: bool,
    #[serde(default)]
    amp_chats: Option<bool>,
    #[serde(default)]
    amp_program: Option<PathBuf>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        let host = std::env::var("HOSTNAME")
            .or_else(|_| fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()))
            .unwrap_or_else(|_| "workstation".into());
        Self {
            client_id: format!("cli_{}", new_ulid()),
            host_label: host,
            namespace: "default".into(),
            server_url: None,
            token: None,
            read_token: None,
            local_archive: None,
            older_archive: None,
            older_port: None,
            send_from: None,
            capture_all_repos: false,
            allowed_repos: Vec::new(),
            workspace_roots: Vec::new(),
            harness_dirs: BTreeMap::new(),
            feedback_enabled: false,
            feedback_url: None,
            auto_update: false,
            amp_chats: None,
            amp_program: None,
        }
    }
}

impl ClientConfig {
    fn has_saved_token(&self) -> bool {
        [&self.token, &self.read_token]
            .into_iter()
            .flatten()
            .any(|t| !t.trim().is_empty())
    }

    // why: a saved token must never reach a server other than the one it was saved for
    fn move_to(&mut self, url: &str, has_new_token: bool) -> std::result::Result<bool, CliError> {
        let target = validate_server_url(url).map_err(map_anyhow_error)?;
        let new = target.as_str().trim_end_matches('/').to_string();
        let same = self
            .server_url
            .as_deref()
            .is_some_and(|s| same_server(s, &target));
        let drop_saved = !same && self.has_saved_token();
        if drop_saved && !has_new_token {
            let old = self.server_url.as_deref().unwrap_or("an unknown server");
            return Err(CliError::new(
                E_AUTH_REQUIRED,
                format!("the saved token is for {old}, so it was not sent to {new}"),
                format!(
                    "Pass --token with a token from {new}, or leave out --url to use the saved server."
                ),
            ));
        }
        // why: what was written before somebody joined a team never goes there, whatever is read again later
        if self.server_url.is_some() && !same {
            self.send_from = Some(Utc::now());
        }
        if !same {
            // why: "all repos" was said for the archive on this computer, not for a team
            if self.local_archive.is_some() || self.is_unnamed_local_archive() {
                self.capture_all_repos = false;
            }
            self.token = None;
            self.read_token = None;
            self.local_archive = None;
            if self.namespace == "local" {
                self.namespace = Self::default().namespace;
            }
        }
        self.server_url = Some(new);
        Ok(drop_saved)
    }

    // why: an old queue does not say which server its uploads were meant for
    fn switch_server(
        &mut self,
        state_dir: &Path,
        url: &str,
        has_new_token: bool,
    ) -> std::result::Result<bool, CliError> {
        let mut next = self.clone();
        let dropped = next.move_to(url, has_new_token)?;
        if let Some(old) = OldArchive::left_by(self, &next, state_dir) {
            next.older_archive = Some(old.db);
            next.older_port = Some(old.port);
            next.send_from = Some(Utc::now());
        }
        finish_old_queue_first(state_dir, &server_id(self), &server_id(&next))
            .map_err(map_anyhow_error)?;
        *self = next;
        Ok(dropped)
    }

    // why: the archive on this computer takes every repo, unless somebody chose which ones
    fn take_all_repos_without_a_list(&mut self) {
        self.capture_all_repos |= self.allowed_repos.is_empty();
    }

    // why: configs from before `local_archive` name an archive made by `up` only by its address
    fn is_unnamed_local_archive(&self) -> bool {
        self.local_archive.is_none()
            && self.namespace == "local"
            && server_id(self).starts_with("http://127.0.0.1:")
    }

    fn url_of_archive(&self, db_path: &Path) -> Option<&str> {
        let is_saved = self.local_archive.as_deref() == Some(db_path);
        self.server_url
            .as_deref()
            .filter(|_| is_saved || self.is_unnamed_local_archive())
    }
}

fn explain_namespace(before: &ClientConfig, now: &ClientConfig) {
    let is_same_archive = before.server_url.is_some() && server_id(before) == server_id(now);
    if is_same_archive && now.namespace != before.namespace {
        eprintln!(
            "The namespace was `{}` and is now `{}`. It is part of the ids of your chats, so chats that the archive already has can appear in it a second time. To go back, run the same command with `--namespace {}`.",
            before.namespace, now.namespace, before.namespace
        );
    }
}

fn parse_harness_kind_alias(raw: &str) -> Option<HarnessKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" | "claude_code" => Some(HarnessKind::ClaudeCode),
        "codex" | "codex-cli" => Some(HarnessKind::Codex),
        "cursor" => Some(HarnessKind::Cursor),
        "copilot" | "github-copilot" | "vscode-copilot" => Some(HarnessKind::Copilot),
        "opencode" | "open-code" => Some(HarnessKind::OpenCode),
        "gemini" | "gemini-cli" | "gemini_cli" => Some(HarnessKind::GeminiCli),
        "antigravity" => Some(HarnessKind::Antigravity),
        "cline" | "roo" | "roo-code" | "kilo" | "kilo-code" => Some(HarnessKind::Cline),
        "pi" => Some(HarnessKind::Pi),
        "amp" => Some(HarnessKind::Amp),
        "goose" => Some(HarnessKind::Goose),
        "grok" | "grok-build" => Some(HarnessKind::Grok),
        "aider" => Some(HarnessKind::Aider),
        _ => None,
    }
}

fn parse_cli_harness_dirs(
    claude_dirs: &[PathBuf],
    raw_pairs: &[String],
) -> Result<BTreeMap<String, Vec<PathBuf>>> {
    let mut out: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for dir in claude_dirs {
        let entry = out
            .entry(HarnessKind::ClaudeCode.as_str().into())
            .or_default();
        let dir = full_path(&dir.to_string_lossy());
        if !entry.contains(&dir) {
            entry.push(dir);
        }
    }
    for spec in raw_pairs {
        let Some((lhs, rhs)) = spec.split_once('=') else {
            bail!(
                "invalid --harness-dir '{spec}': expected HARNESS=PATH (e.g. claude-code=/home/you/claude-work)"
            );
        };
        let Some(kind) = parse_harness_kind_alias(lhs) else {
            bail!(
                "unknown harness '{lhs}' in --harness-dir (supported: claude-code, codex, cursor, copilot, opencode, gemini-cli, cline, pi, amp, goose, grok, antigravity)"
            );
        };
        let path_str = rhs.trim();
        if path_str.is_empty() {
            bail!("invalid --harness-dir '{spec}': path must not be empty");
        }
        let p = full_path(path_str);
        let entry = out.entry(kind.as_str().into()).or_default();
        if !entry.contains(&p) {
            entry.push(p);
        }
    }
    Ok(out)
}

// why: the service starts in another folder, so a saved path must not depend on the current one
fn full_path(raw: &str) -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let path = match (raw.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(raw),
    };
    std::path::absolute(&path).unwrap_or(path)
}

fn not_there_yet(dir: &Path) -> String {
    format!(
        "Note: {} does not exist. Tapekeep reads it as soon as it appears.",
        dir.display()
    )
}

fn missing_one_shot_dir(dir: &Path) -> String {
    format!("Note: {} does not exist (skipped).", dir.display())
}

fn claude_folders_not_read(
    cfg: &ClientConfig,
    cli_harness_dirs: &BTreeMap<String, Vec<PathBuf>>,
) -> Vec<PathBuf> {
    build_discovery_config(&[], &[], &cfg.harness_dirs, cli_harness_dirs).claude_folders_not_read()
}

fn print_claude_folders(not_read: &[PathBuf]) {
    if let Some(hint) = claude_folders_hint(not_read) {
        let _ = writeln!(io::stdout(), "\n{hint}");
    }
}

fn claude_folders_hint(folders: &[PathBuf]) -> Option<String> {
    let name = |folder: &PathBuf| {
        let name = folder.file_name().unwrap_or_default();
        format!("~/{}", name.to_string_lossy())
    };
    // why: control characters in a name could change what the terminal shows
    let is_printable = |(name, _): &(String, _)| !name.contains(char::is_control);
    let shown = folders.iter().map(|folder| (name(folder), folder));
    let (names, folders): (Vec<_>, Vec<_>) = shown.filter(is_printable).unzip();
    if names.is_empty() {
        return None;
    }
    let label = if names.len() == 1 {
        "Unwatched Claude Code profile"
    } else {
        "Unwatched Claude Code profiles"
    };
    let is_plain_home = |name: &str| {
        name[2..]
            .chars()
            .all(|c| c.is_alphanumeric() || "._-".contains(c))
    };
    let all_plain = names.iter().all(|name| is_plain_home(name));
    let command = if cfg!(windows) && !all_plain {
        let full: Vec<_> = folders.iter().map(|f| f.to_string_lossy()).collect();
        let mut words = vec!["tapekeep", "harnesses", "add", "claude-code"];
        words.extend(full.iter().map(|s| s.as_ref()));
        quoting::command(&words)
    } else {
        let args: Vec<String> = names
            .iter()
            .zip(folders)
            .map(|(name, folder)| {
                if is_plain_home(name) {
                    name.clone()
                } else {
                    quoting::command(&[&folder.to_string_lossy()])
                }
            })
            .collect();
        format!("tapekeep harnesses add claude-code {}", args.join(" "))
    };
    Some(format!(
        "{label}: {}\n  Add with: {command}",
        names.join(", "),
    ))
}

fn merge_harness_dirs(
    dst: &mut BTreeMap<String, Vec<PathBuf>>,
    src: &BTreeMap<String, Vec<PathBuf>>,
) {
    for (k, dirs) in src {
        let entry = dst.entry(k.clone()).or_default();
        for d in dirs {
            if !entry.contains(d) {
                entry.push(d.clone());
            }
        }
    }
}

fn keep_folders_from_the_shell(cfg: &mut ClientConfig) {
    for (kind, dir) in DiscoveryConfig::folders_only_the_shell_knows() {
        add_harness_path_to_config(cfg, kind, &dir);
    }
}

fn add_harness_path_to_config(cfg: &mut ClientConfig, kind: HarnessKind, path: &Path) -> bool {
    if kind == HarnessKind::Aider {
        if cfg.workspace_roots.iter().any(|p| p == path) {
            return false;
        }
        cfg.workspace_roots.push(path.to_path_buf());
        return true;
    }
    let entry = cfg
        .harness_dirs
        .entry(kind.as_str().to_string())
        .or_default();
    if entry.iter().any(|p| p == path) {
        return false;
    }
    entry.push(path.to_path_buf());
    true
}

fn remove_harness_path_from_config(cfg: &mut ClientConfig, kind: HarnessKind, path: &Path) -> bool {
    if kind == HarnessKind::Aider {
        let before = cfg.workspace_roots.len();
        cfg.workspace_roots.retain(|p| p != path);
        return cfg.workspace_roots.len() < before;
    }
    let key = kind.as_str().to_string();
    let mut removed = false;
    if let Some(list) = cfg.harness_dirs.get_mut(&key) {
        let before = list.len();
        list.retain(|p| p != path);
        removed = list.len() < before;
    }
    if cfg.harness_dirs.get(&key).is_some_and(Vec::is_empty) {
        cfg.harness_dirs.remove(&key);
    }
    removed
}

fn probe_single_harness_dir(kind: HarnessKind, path: &Path) -> (usize, u64) {
    let Some(adapter) = adapter_for(kind) else {
        return (0, 0);
    };
    let mut dcfg = DiscoveryConfig {
        home_dir: PathBuf::from("/nonexistent-tapekeep-probe"),
        claude_config_dir: None,
        codex_home: None,
        cursor_user_dir: None,
        vscode_user_dir: None,
        cline_sessions_dir: None,
        opencode_data_dir: None,
        kilo_data_dir: None,
        gemini_dir: None,
        pi_agent_dir: None,
        amp_data_dir: None,
        goose_data_dir: None,
        windsurf_dir: None,
        workspace_roots: Vec::new(),
        extra_harness_dirs: BTreeMap::new(),
    };
    if kind == HarnessKind::Aider {
        dcfg.workspace_roots.push(path.to_path_buf());
    } else {
        dcfg.add_harness_dir(kind, path.to_path_buf());
    }
    let found = adapter.discover(&dcfg);
    let bytes: u64 = found.iter().map(|s| s.size_bytes).sum();
    (found.len(), bytes)
}

fn prompt_line(reader: &mut impl BufRead, prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut buf = String::new();
    let n = reader.read_line(&mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(buf.trim().to_string()))
}

fn format_human_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn print_harness_inventory(items: &[HarnessInventoryItem]) {
    println!("Supported harnesses and monitored locations (100% read-only local scan):\n");
    for item in items {
        let tier = match item.tier {
            AdapterTier::Tier1Verified => "ready",
            AdapterTier::Tier2Planned => "planned",
            AdapterTier::Tier3UnsupportedPassive => "unsupported",
        };
        println!(
            "  {:<13} {:<14} [{:<11}]  {} file(s), {}",
            item.harness.as_str(),
            item.display_name,
            tier,
            item.total_sources,
            format_human_bytes(item.total_bytes)
        );
        if item.locations.is_empty() {
            println!("      [default]  {}", item.standard_location_hint);
        } else {
            for loc in &item.locations {
                let state = if loc.is_closed {
                    "Tapekeep may not open it".to_string()
                } else if loc.exists {
                    format!(
                        "{} file(s), {}",
                        loc.source_count,
                        format_human_bytes(loc.total_bytes)
                    )
                } else {
                    "not present".to_string()
                };
                println!(
                    "      [{:<7}]  {} ({state})",
                    loc.origin,
                    printable(&loc.path.to_string_lossy())
                );
            }
        }
    }
}

fn config_file_mtime(config_dir: &Path) -> Option<SystemTime> {
    fs::metadata(config_dir.join("config.toml"))
        .ok()
        .and_then(|m| m.modified().ok())
}

// why: reload config.toml when mtime changes so `tapekeep harnesses add` takes effect in live watchers without restarting
fn refresh_live_watch_config(
    config_dir: &Path,
    cfg: &mut ClientConfig,
    all_repos_on: Option<&str>,
    cli_harness_dirs: &BTreeMap<String, Vec<PathBuf>>,
    last_mtime: &mut Option<SystemTime>,
) {
    let cur = config_file_mtime(config_dir);
    if cur.is_none() || cur == *last_mtime {
        return;
    }
    if let Ok(mut fresh) = load_config(config_dir) {
        merge_harness_dirs(&mut fresh.harness_dirs, cli_harness_dirs);
        if fresh.server_url.is_none()
            || (fresh.token.is_none() && fresh.server_url == cfg.server_url)
        {
            fresh.server_url = cfg.server_url.clone();
            fresh.local_archive = cfg.local_archive.clone();
            fresh.send_from = cfg.send_from;
            fresh.token = cfg.token.clone();
        }
        // why: "all repos" was said for the server at the start, and another one has its own choice
        if all_repos_on.is_some_and(|server| server == server_id(&fresh)) {
            fresh.capture_all_repos = true;
        }
        let custom_count: usize = fresh.harness_dirs.values().map(Vec::len).sum();
        *cfg = fresh;
        *last_mtime = cur;
        eprintln!(
            "tapekeep watch: reloaded updated config.toml ({custom_count} custom harness dir(s), {} workspace root(s))",
            cfg.workspace_roots.len()
        );
    }
}

fn build_discovery_config(
    saved_roots: &[PathBuf],
    cli_roots: &[PathBuf],
    saved_harness_dirs: &BTreeMap<String, Vec<PathBuf>>,
    cli_harness_dirs: &BTreeMap<String, Vec<PathBuf>>,
) -> DiscoveryConfig {
    let mut dcfg = DiscoveryConfig::from_env();
    for root in saved_roots.iter().chain(cli_roots.iter()) {
        if !dcfg.workspace_roots.contains(root) {
            dcfg.workspace_roots.push(root.clone());
        }
    }
    for map in [saved_harness_dirs, cli_harness_dirs] {
        for (key, dirs) in map {
            if let Some(kind) = parse_harness_kind_alias(key) {
                for dir in dirs {
                    dcfg.add_harness_dir(kind, full_path(&dir.to_string_lossy()));
                }
            }
        }
    }
    dcfg
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

fn default_config_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("tapekeep");
    }
    home_dir().join(".config/tapekeep")
}

fn default_state_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(xdg).join("tapekeep");
    }
    home_dir().join(".local/state/tapekeep")
}

fn load_config(config_dir: &Path) -> Result<ClientConfig> {
    Ok(saved_config(config_dir)?.unwrap_or_default())
}

fn saved_config(config_dir: &Path) -> Result<Option<ClientConfig>> {
    let path = config_dir.join("config.toml");
    let raw = match while_in_use(READ_WAIT, || fs::read_to_string(&path)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        raw => raw.with_context(|| format!("read {}", path.display()))?,
    };
    let config = toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(config))
}

fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // why: mode() only sets permissions on creation, so tighten an existing regular file too
    #[cfg(unix)]
    if file.metadata()?.is_file() {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)
}

fn save_config(config_dir: &Path, cfg: &ClientConfig) -> Result<PathBuf> {
    fs::create_dir_all(config_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(config_dir, fs::Permissions::from_mode(0o700));
    }
    let path = config_dir.join("config.toml");
    let raw = toml::to_string_pretty(cfg)?;
    // why: a kill while the file is being written must leave the old config in place
    let target = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let unfinished = target.with_file_name(format!("config.toml.new-{}", new_ulid()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&unfinished).and_then(|mut file| {
        file.write_all(raw.as_bytes())?;
        file.sync_all()
    });
    let replaced =
        written.and_then(|()| while_in_use(SAVE_WAIT, || fs::rename(&unfinished, &target)));
    if let Err(e) = replaced {
        let _ = fs::remove_file(&unfinished);
        if is_in_use(&e) {
            bail!(
                "Windows did not let {} be replaced, so nothing was saved ({e}). Another program may have it open: close it there, then run the same command again.",
                target.display()
            );
        }
        return Err(e.into());
    }
    Ok(path)
}

fn broken_policy(path: &Path, why: &dyn std::fmt::Display) -> CliError {
    CliError::new(
        E_INVALID_INPUT,
        format!(
            "cannot use {}: {}",
            path.display(),
            why.to_string().trim_end()
        ),
        "Correct the file, then run the same command again. Nothing is collected with a broken redaction rule.",
    )
}

fn load_redactor_with_mode(
    config_dir: &Path,
    state_dir: &Path,
    read_only: bool,
) -> std::result::Result<Redactor, CliError> {
    let policy_path = config_dir.join("redact.toml");
    let policy = if policy_path.exists() {
        let raw = fs::read_to_string(&policy_path).map_err(|e| broken_policy(&policy_path, &e))?;
        RedactionPolicy::from_toml_str(&raw).map_err(|e| broken_policy(&policy_path, &e))?
    } else {
        RedactionPolicy::default()
    };
    let key_path = state_dir.join("redact-placeholder.key");
    let key = if read_only {
        if key_path.exists() {
            let bytes = fs::read(&key_path)
                .with_context(|| format!("read {}", key_path.display()))
                .map_err(map_anyhow_error)?;
            if bytes.len() == 32 {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&bytes);
                arr
            } else {
                [0x5au8; 32]
            }
        } else {
            [0x5au8; 32]
        }
    } else {
        load_or_create_placeholder_key(&key_path).map_err(map_anyhow_error)?
    };
    let compile = || Redactor::compile(&policy, key).map_err(|e| broken_policy(&policy_path, &e));
    tapekeep_harnesses::parsers::set_preview_redactor(compile()?);
    compile()
}

fn load_redactor(config_dir: &Path, state_dir: &Path) -> std::result::Result<Redactor, CliError> {
    load_redactor_with_mode(config_dir, state_dir, false)
}

fn load_global_traceignore(config_dir: &Path) -> Result<TraceIgnore> {
    let path = config_dir.join("traceignore");
    if !path.exists() {
        return Ok(TraceIgnore::empty());
    }
    let raw = fs::read_to_string(&path)?;
    Ok(TraceIgnore::from_lines(&raw)?)
}

pub fn validate_server_url(raw: &str) -> Result<Url> {
    let parsed = Url::parse(raw.trim()).with_context(|| format!("invalid server URL '{raw}'"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("server URL missing host"))?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" => {
            if host == "127.0.0.1" || host == "::1" || host == "[::1]" || host == "localhost" {
                Ok(parsed)
            } else {
                bail!(
                    "refusing plain http:// for non-loopback host '{host}': HTTPS is mandatory off loopback"
                );
            }
        }
        other => bail!("unsupported URL scheme '{other}' (expected https:// or loopback http://)"),
    }
}

fn build_pinned_client() -> Result<Client> {
    Ok(Client::builder()
        .redirect(redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .user_agent(format!("tapekeep-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()?)
}

pub(crate) fn untrusted_certificate(err: &dyn std::error::Error) -> Option<String> {
    std::iter::successors(Some(err), |e| e.source())
        .map(ToString::to_string)
        .find(|text| text.contains("certificate"))
}

pub(crate) const CERTIFICATE_HINT: &str = "This computer does not trust the server's certificate. If your team uses its own, install it here first: https://tapekeep.dev/docs#vpc. If not, ask whoever runs the server whether it has expired.";

fn send_error(err: &dyn std::error::Error) -> CliError {
    match untrusted_certificate(err) {
        Some(why) => CliError::new(
            E_SERVER_UNREACHABLE,
            format!("{err}: {why}"),
            CERTIFICATE_HINT,
        ),
        None => map_anyhow_error(err),
    }
}

fn map_anyhow_error(err: impl std::fmt::Display) -> CliError {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("invalid handle") {
        return CliError::new(
            E_USAGE,
            msg,
            "Pass `--handle` with 2 to 32 characters: only a-z, 0-9, `.`, `_` and `-`.",
        );
    }
    if lower.contains("disk is full") {
        return CliError::new(
            E_INTERNAL,
            msg,
            "Free some space on the disk, then run the same command again.",
        );
    }
    if lower.contains("disk i/o error") {
        return CliError::new(
            E_INTERNAL,
            msg,
            "The disk may be full. Free some space, then run the same command again. If the error stays, check the disk.",
        );
    }
    if lower.contains("e_feedback_disabled") {
        return CliError::new(
            E_FEEDBACK_DISABLED,
            msg,
            "Run `tapekeep feedback enable` to opt in, or use `--dry-run` to preview locally.",
        );
    }
    if lower.contains("error sending request") {
        return CliError::new(
            E_SERVER_UNREACHABLE,
            msg,
            format!(
                "Check that the server is running. For a local archive: `{UP}`. For a team server: check --url and your network."
            ),
        );
    }
    if lower.contains("token not set")
        || lower.contains("unauthorized")
        || lower.contains("http 401")
        || lower.contains("http 403")
    {
        return CliError::new(
            E_AUTH_REQUIRED,
            msg,
            "Run `tapekeep login --url <http(s)://host:7620> --token <token>`.",
        );
    }
    if lower.contains("404") || lower.contains("not found") {
        return CliError::new(
            E_NOT_FOUND,
            msg,
            "Run `tapekeep search --json` to list valid archived sessions.",
        );
    }
    if lower.contains("http 426") || lower.contains("protocol version") {
        return CliError::new(
            E_PROTOCOL_MISMATCH,
            msg,
            "Upgrade `tapekeep` and `tapekeepd` so both use protocol version 1.",
        );
    }
    if lower.contains("refusing plain http://")
        || lower.contains("invalid ")
        || lower.contains("unsupported ")
        || lower.contains("server url not set")
    {
        return CliError::new(
            E_USAGE,
            msg,
            "Pass a valid loopback http:// or remote https:// server URL.",
        );
    }
    CliError::new(
        E_INTERNAL,
        msg,
        "Run `tapekeep doctor` to inspect local and remote archive diagnostics.",
    )
}

fn token_refused(next: &str) -> CliError {
    CliError::new(
        E_AUTH_REQUIRED,
        "the server does not accept this token: it is wrong, revoked or expired",
        format!("Get a new one from your admin and {next}."),
    )
}

async fn check_http_response(resp: HttpResponse) -> std::result::Result<HttpResponse, CliError> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    if status == 401 {
        return Err(token_refused(
            "run `tapekeep login --read-token <new-token>`",
        ));
    }
    let body = resp.text().await.unwrap_or_default();
    if let Ok(env) = serde_json::from_str::<ApiErrorEnvelope>(&body) {
        return Err(CliError::new(
            env.error.code,
            env.error.message,
            env.error.hint,
        ));
    }
    let (code, hint) = match status {
        401 | 403 => (
            E_AUTH_REQUIRED,
            "Pass a valid scoped token via --token or run `tapekeep login`.",
        ),
        404 => (
            E_NOT_FOUND,
            "Run `tapekeep search --json` to check valid session UIDs.",
        ),
        426 => (
            E_PROTOCOL_MISMATCH,
            "Upgrade `tapekeep` or `tapekeepd` so both speak protocol v1.",
        ),
        400 | 422 => (
            E_INVALID_INPUT,
            "Verify CLI flags and arguments with `tapekeep --help`.",
        ),
        _ => (
            E_SERVER_UNREACHABLE,
            "Check `tapekeep doctor` and confirm tapekeepd is healthy.",
        ),
    };
    Err(CliError::new(code, format!("HTTP {status}: {body}"), hint))
}

fn greet(
    cfg: DiscoveryConfig,
    installed_at: Option<u64>,
    save: Option<&Path>,
    json: bool,
) -> io::Result<u8> {
    use moment::Scene as _;
    // why: an installer that asks a question of its own needs to know that no card was shown
    if installed_at.is_some() && !moment::can_play() {
        return Ok(hello::NO_ROOM);
    }
    let mut scene = hello::Hello::new(cfg, installed_at);
    if let Some(path) = save {
        hello::KIT.save_as(&mut scene, path)?;
    } else if json || !moment::can_play() {
        scene.finish();
    }
    if json {
        println!(
            "{}",
            serde_json::json!({ "text": scene.words(), "image": save })
        );
        return Ok(0);
    }
    if let Some(path) = save {
        println!("Saved {}", moment::in_home(path));
        return Ok(0);
    }
    hello::KIT.play(&mut scene)
}

fn is_help_all(args: &[std::ffi::OsString]) -> bool {
    args.len() == 3 && args[1] == "help" && (args[2] == "--all" || args[2] == "-a")
}

fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    {
        // why: Windows defaults the main thread to a 1 MiB stack, which unoptimized
        // debug builds of clap's command tree can exceed before reaching run_cli.
        if let Ok(handle) = std::thread::Builder::new()
            .name("tapekeep-main".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(main_entry)
        {
            match handle.join() {
                Ok(code) => return code,
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
    }
    main_entry()
}

#[tokio::main]
async fn main_entry() -> std::process::ExitCode {
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if is_help_all(&raw_args) {
        let mut cmd =
            <Cli as clap::CommandFactory>::command().help_template(ROOT_ALL_HELP_TEMPLATE);
        print!("{}", cmd.render_help());
        return std::process::ExitCode::SUCCESS;
    }
    let mut cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) if err.use_stderr() && std::env::args_os().any(|a| a == "--json") => {
            let err = usage_error(&err);
            err.print_stderr(true);
            return std::process::ExitCode::from(u8::try_from(err.exit_code()).unwrap_or(1));
        }
        Err(err) => err.exit(),
    };
    let json_mode = cli.json;
    if let Command::Hello { installed_at, save } = &cli.cmd {
        let config_dir = cli.config_dir.clone().unwrap_or_else(default_config_dir);
        let cli_harness_dirs = match parse_cli_harness_dirs(&cli.claude_dir, &cli.harness_dir) {
            Ok(dirs) => dirs,
            Err(err) => {
                map_anyhow_error(err).print_stderr(json_mode);
                return std::process::ExitCode::from(1);
            }
        };
        let saved = load_config(&config_dir).unwrap_or_default();
        let discovery = build_discovery_config(
            &saved.workspace_roots,
            &[],
            &saved.harness_dirs,
            &cli_harness_dirs,
        );
        match greet(discovery, *installed_at, save.as_deref(), json_mode) {
            // why: the installer still has to say how to reach the program, so it starts `setup` itself
            Ok(code) if code == hello::START && installed_at.is_none() => {
                cli.cmd = Command::Setup(setup_wizard::SetupOptions {
                    interval_secs: EVERY_SECS,
                    ..setup_wizard::SetupOptions::default()
                });
            }
            Ok(code) => {
                return std::process::ExitCode::from(code);
            }
            Err(err) => {
                map_anyhow_error(err).print_stderr(json_mode);
                return std::process::ExitCode::from(1);
            }
        }
    }
    if let Err(err) = Box::pin(run_cli(cli)).await {
        err.print_stderr(json_mode);
        return std::process::ExitCode::from(u8::try_from(err.exit_code()).unwrap_or(1));
    }
    if OUTPUT_LOST.load(Ordering::Relaxed) {
        return std::process::ExitCode::from(1);
    }
    std::process::ExitCode::SUCCESS
}

async fn run_cli(mut cli: Cli) -> std::result::Result<(), CliError> {
    cli.token = cli.token.filter(|t| !t.trim().is_empty());
    let json_mode = cli.json;
    let config_dir = cli.config_dir.unwrap_or_else(default_config_dir);
    let state_dir = cli.state_dir.unwrap_or_else(default_state_dir);
    let cli_harness_dirs =
        parse_cli_harness_dirs(&cli.claude_dir, &cli.harness_dir).map_err(map_anyhow_error)?;
    let keeps_or_watches = matches!(
        cli.cmd,
        Command::Setup(_)
            | Command::Init { .. }
            | Command::Connect { .. }
            | Command::Watch { once: false, .. }
            | Command::Up { .. }
            | Command::Service { .. }
    );
    for dir in cli_harness_dirs.values().flatten() {
        if !json_mode && !dir.exists() {
            let note = if keeps_or_watches {
                not_there_yet(dir)
            } else {
                missing_one_shot_dir(dir)
            };
            eprintln!("{note}");
        }
    }

    let mut cmd = cli.cmd;
    if let Command::Preview { harness, .. }
    | Command::Search { harness, .. }
    | Command::Failures { harness, .. }
    | Command::Export { harness, .. } = &mut cmd
        && let Some(raw) = harness
    {
        *raw = canonical_harness(raw)?;
    }
    // why: a usage error must not depend on which server has the archive port
    if let Command::Watch {
        otlp_listen: Some(_),
        once: true,
        ..
    } = &cmd
    {
        return Err(CliError::new(
            E_USAGE,
            "`--otlp-listen` can take telemetry only while this command keeps running, so it does not work with `--once`.",
            "Run `tapekeep watch --otlp-listen <address>` and leave it running. It also works next to `tapekeep up`.",
        ));
    }
    if let Command::Up {
        port,
        db,
        leave_team,
        ..
    } = &mut cmd
    {
        let default_db = usual_archive(&state_dir);
        let db_path =
            std::path::absolute(db.as_ref().unwrap_or(&default_db)).map_err(map_anyhow_error)?;
        let cfg = load_config(&config_dir).map_err(map_anyhow_error)?;
        let leave = command_to_leave(&cfg, &state_dir, db.as_ref().map(|_| db_path.as_path()));
        let has_person = !json_mode && io::stdin().is_terminal() && io::stdout().is_terminal();
        let may_go_on = {
            let mut keyboard = has_person.then(|| io::stdin().lock());
            let keyboard = keyboard.as_mut().map(|k| k as &mut dyn BufRead);
            may_leave_team(&cfg, &leave, *leave_team, keyboard, &mut io::stdout())?
        };
        if !may_go_on {
            return Ok(());
        }
        let places = Places {
            config_dir: &config_dir,
            db_path: &db_path,
            saved_url: cfg.url_of_archive(&db_path),
            command: UP,
        };
        let http = build_pinned_client().map_err(map_anyhow_error)?;
        let port = match *port {
            Some(port) => port,
            None => *port.insert(places.known_port(&http).await.unwrap_or(DEFAULT_PORT)),
        };
        places.refuse_stranger(&http, port).await?;
    }

    match cmd {
        Command::Setup(opts) => {
            setup_wizard::run(setup_wizard::SetupContext {
                opts,
                cli_url: cli.url,
                cli_token: cli.token,
                cli_harness_dirs: &cli_harness_dirs,
                json_mode,
                config_dir: &config_dir,
                state_dir: &state_dir,
            })
            .await
        }

        Command::Hello { .. } => Ok(()),

        Command::Discover { workspace } => {
            let saved = load_config(&config_dir).unwrap_or_default();
            let folders = build_discovery_config(
                &saved.workspace_roots,
                &workspace,
                &saved.harness_dirs,
                &cli_harness_dirs,
            );
            let report = discover_all(&folders);
            let not_read = folders.claude_folders_not_read();
            for place in report.closed.iter().filter(|_| !json_mode) {
                let _ = writeln!(
                    io::stdout(),
                    "Tapekeep may not open {} ({}), so chats in there are missing here",
                    place.path.display(),
                    place.harness.as_str()
                );
            }
            if json_mode {
                let mut report = serde_json::to_value(&report).map_err(map_anyhow_error)?;
                report["claude_folders_not_read"] = serde_json::json!(not_read);
                let txt = serde_json::to_string_pretty(&report).map_err(map_anyhow_error)?;
                let _ = writeln!(io::stdout(), "{txt}");
                return Ok(());
            }
            if report.sources.is_empty() {
                let _ = writeln!(
                    io::stdout(),
                    "No local coding-harness session files detected."
                );
                let _ = writeln!(
                    io::stdout(),
                    "Tip: pass --claude-dir <path> or --harness-dir <harness=path> for custom profile locations, or run `tapekeep demo`."
                );
                if amp::has_been_used() {
                    let _ = writeln!(io::stdout(), "{}", amp::ON_ITS_SERVER);
                }
                print_claude_folders(&not_read);
                return Ok(());
            }
            let _ = writeln!(
                io::stdout(),
                "{:<14} {:<24} {:>10}  PATH / NOTE",
                "HARNESS",
                "TIER",
                "BYTES"
            );
            let _ = writeln!(io::stdout(), "{}", "-".repeat(88));
            for src in &report.sources {
                let tier = match src.tier {
                    AdapterTier::Tier1Verified => "tier-1 (verified)",
                    AdapterTier::Tier2Planned => "tier-2 (planned)",
                    AdapterTier::Tier3UnsupportedPassive => "tier-3 (unsupported)",
                };
                if writeln!(
                    io::stdout(),
                    "{:<14} {:<24} {:>10}  {}\n{:>52}{}",
                    src.harness.as_str(),
                    tier,
                    src.size_bytes,
                    printable(&src.path.to_string_lossy()),
                    "",
                    for_reader(&src.note)
                )
                .is_err()
                {
                    return Ok(());
                }
            }
            let _ = writeln!(
                io::stdout(),
                "\nRead-only scan complete: 0 bytes uploaded, 0 files modified."
            );
            if amp::has_been_used() {
                let _ = writeln!(io::stdout(), "{}", amp::ON_ITS_SERVER);
            }
            print_claude_folders(&not_read);
            Ok(())
        }

        Command::Audit {
            share,
            workspace,
            expiring_within_days,
            claude_retention_days,
        } => {
            let redactor = load_redactor_with_mode(&config_dir, &state_dir, true)?;
            let global_ignore = load_global_traceignore(&config_dir).map_err(map_anyhow_error)?;
            let saved = load_config(&config_dir).unwrap_or_default();
            let dcfg = build_discovery_config(
                &saved.workspace_roots,
                &workspace,
                &saved.harness_dirs,
                &cli_harness_dirs,
            );
            let report = audit::run_local_audit(
                &dcfg,
                &redactor,
                &global_ignore,
                expiring_within_days,
                claude_retention_days,
            );
            if json_mode {
                let txt = serde_json::to_string_pretty(&report).map_err(map_anyhow_error)?;
                let _ = writeln!(io::stdout(), "{txt}");
            } else if share {
                let _ = write!(io::stdout(), "{}", audit::format_audit_share_card(&report));
            } else {
                let _ = write!(io::stdout(), "{}", audit::format_audit_report(&report));
            }
            Ok(())
        }

        Command::Amp { switch } => {
            let is_on = switch == "on";
            let before = load_config(&config_dir).map_err(map_anyhow_error)?;
            let mut cfg = before.clone();
            cfg.amp_chats = Some(is_on);
            cfg.amp_program = amp::installed();
            let saved = save_changes(&config_dir, &before, &cfg, Server::AsSaved)?.path;
            if !is_on {
                amp::clear_leftovers(&state_dir);
            }
            if json_mode {
                let answer = serde_json::json!({"amp_chats": is_on, "amp_program": cfg.amp_program, "config_path": saved});
                println!("{answer}");
                return Ok(());
            }
            if is_on {
                println!(
                    "Tapekeep now gets your Amp chats from Amp's server, with your amp program."
                );
                println!("If Tapekeep is running, it begins by itself. If not: {UP}");
                if let Some(program) = &cfg.amp_program {
                    println!("The amp program is {}", program.display());
                }
                if amp::ready().is_none() {
                    println!("First install amp and sign in with: amp login");
                }
            } else {
                println!(
                    "Tapekeep no longer gets your Amp chats. The ones in your archive stay there."
                );
            }
            Ok(())
        }

        Command::Harnesses { action } => match action.unwrap_or(HarnessesAction::List) {
            HarnessesAction::List => {
                let saved = load_config(&config_dir).unwrap_or_default();
                let dcfg = build_discovery_config(
                    &saved.workspace_roots,
                    &[],
                    &saved.harness_dirs,
                    &cli_harness_dirs,
                );
                let inventory = inspect_harness_inventory(&dcfg);
                if json_mode {
                    let txt = serde_json::to_string_pretty(&inventory).map_err(map_anyhow_error)?;
                    let _ = writeln!(io::stdout(), "{txt}");
                } else {
                    print_harness_inventory(&inventory);
                    let _ = writeln!(
                        io::stdout(),
                        "\nAdd custom profile folders interactively with: tapekeep harnesses add"
                    );
                    let _ = writeln!(
                        io::stdout(),
                        "Or add one directly: tapekeep harnesses add claude-code ~/claude-work"
                    );
                }
                Ok(())
            }
            HarnessesAction::Add { harness, paths } => match (harness, paths.is_empty()) {
                (Some(h_raw), false) => {
                    let kind = parse_harness_kind_alias(&h_raw).ok_or_else(|| {
                        CliError::new(
                            E_USAGE,
                            format!("unknown harness '{h_raw}'"),
                            "Use one of: claude-code, codex, cursor, copilot, gemini-cli, opencode, cline, pi, amp, goose, grok, antigravity.",
                        )
                    })?;
                    let before = load_config(&config_dir).map_err(map_anyhow_error)?;
                    let mut cfg = before.clone();
                    let mut entries = Vec::with_capacity(paths.len());
                    for p_raw in &paths {
                        let expanded = full_path(&p_raw.to_string_lossy());
                        let added = add_harness_path_to_config(&mut cfg, kind, &expanded);
                        let (files_found, bytes_found) = probe_single_harness_dir(kind, &expanded);
                        entries.push((expanded, added, files_found, bytes_found));
                    }
                    let saved = save_changes(&config_dir, &before, &cfg, Server::AsSaved)?.path;
                    if json_mode {
                        let payload = if entries.len() == 1 {
                            let (expanded, added, files_found, bytes_found) = &entries[0];
                            serde_json::json!({
                                "harness": kind.as_str(),
                                "path": expanded,
                                "added": added,
                                "exists": expanded.exists(),
                                "files_found": files_found,
                                "bytes_found": bytes_found,
                                "config_path": saved,
                            })
                        } else {
                            let added_count =
                                entries.iter().filter(|(_, added, _, _)| *added).count();
                            let items: Vec<_> = entries
                                .iter()
                                .map(|(expanded, added, files_found, bytes_found)| {
                                    serde_json::json!({
                                        "path": expanded,
                                        "added": added,
                                        "exists": expanded.exists(),
                                        "files_found": files_found,
                                        "bytes_found": bytes_found,
                                    })
                                })
                                .collect();
                            serde_json::json!({
                                "harness": kind.as_str(),
                                "added_count": added_count,
                                "entries": items,
                                "config_path": saved,
                            })
                        };
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&payload).unwrap_or_default()
                        );
                    } else {
                        for (expanded, added, files_found, bytes_found) in &entries {
                            let verb = if *added {
                                "Saved"
                            } else {
                                "Already configured"
                            };
                            println!(
                                "{verb} {} under {} ({} file(s), {} bytes).",
                                expanded.display(),
                                kind.as_str(),
                                files_found,
                                bytes_found
                            );
                            if !expanded.exists() {
                                println!("{}", not_there_yet(expanded));
                            }
                        }
                        println!("Config updated at {}. {WHEN_IT_IS_READ}", saved.display());
                    }
                    Ok(())
                }
                (Some(_), true) | (None, false) => Err(CliError::new(
                    E_USAGE,
                    "pass both <harness> and at least one <path>, or omit both for the interactive wizard",
                    "Example: `tapekeep harnesses add claude-code ~/claude-work` or `tapekeep harnesses add`.",
                )),
                (None, true) => {
                    let mut cfg = load_config(&config_dir).map_err(map_anyhow_error)?;
                    let dcfg = build_discovery_config(
                        &cfg.workspace_roots,
                        &[],
                        &cfg.harness_dirs,
                        &cli_harness_dirs,
                    );
                    print_harness_inventory(&inspect_harness_inventory(&dcfg));
                    let stdin = io::stdin();
                    let mut reader = stdin.lock();
                    let mut added_count = 0usize;
                    while let Some(h_input) = prompt_line(
                        &mut reader,
                        "\nHarness to add a folder for (e.g. claude-code, codex, cursor, copilot, amp, goose; Enter to finish): ",
                    )
                    .map_err(map_anyhow_error)?
                    {
                        if h_input.is_empty() {
                            break;
                        }
                        let Some(kind) = parse_harness_kind_alias(&h_input) else {
                            println!(
                                "Unknown harness '{h_input}'. Supported: claude-code, codex, cursor, copilot, gemini-cli, opencode, cline, pi, amp, goose, grok, antigravity."
                            );
                            continue;
                        };
                        let Some(p_input) = prompt_line(
                            &mut reader,
                            &format!("Folder path for {} (e.g. ~/claude-work): ", kind.as_str()),
                        )
                        .map_err(map_anyhow_error)?
                        else {
                            break;
                        };
                        if p_input.is_empty() {
                            println!("Skipped empty path.");
                            continue;
                        }
                        let expanded = full_path(&p_input);
                        let before = cfg.clone();
                        let added = add_harness_path_to_config(&mut cfg, kind, &expanded);
                        let (files_found, bytes_found) = probe_single_harness_dir(kind, &expanded);
                        let saved = save_changes(&config_dir, &before, &cfg, Server::AsSaved)?;
                        cfg = saved.config;
                        let saved = saved.path;
                        if added {
                            added_count += 1;
                            println!(
                                "Saved {} under {} ({} file(s), {} bytes) in {}.",
                                expanded.display(),
                                kind.as_str(),
                                files_found,
                                bytes_found,
                                saved.display()
                            );
                        } else {
                            println!(
                                "{} is already configured under {} ({} file(s)).",
                                expanded.display(),
                                kind.as_str(),
                                files_found
                            );
                        }
                        if !expanded.exists() {
                            println!("{}", not_there_yet(&expanded));
                        }
                        let more = prompt_line(&mut reader, "Add another location? [y/N]: ")
                            .map_err(map_anyhow_error)?
                            .unwrap_or_default();
                        if !matches!(more.to_ascii_lowercase().as_str(), "y" | "yes") {
                            break;
                        }
                    }
                    if added_count > 0 {
                        println!(
                            "\nAdded {added_count} custom harness folder(s). {WHEN_IT_IS_READ}"
                        );
                    } else {
                        println!("\nNo new folders added.");
                    }
                    Ok(())
                }
            },
            HarnessesAction::Remove { harness, path } => {
                let kind = parse_harness_kind_alias(&harness).ok_or_else(|| {
                    CliError::new(
                        E_USAGE,
                        format!("unknown harness '{harness}'"),
                        "Use one of: claude-code, codex, cursor, copilot, gemini-cli, opencode, cline, pi, amp, goose, grok, antigravity.",
                    )
                })?;
                let before = load_config(&config_dir).map_err(map_anyhow_error)?;
                let mut cfg = before.clone();
                let expanded = full_path(&path.to_string_lossy());
                let removed = remove_harness_path_from_config(&mut cfg, kind, &expanded);
                let saved = save_changes(&config_dir, &before, &cfg, Server::AsSaved)?.path;
                if json_mode {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "harness": kind.as_str(),
                            "path": expanded,
                            "removed": removed,
                            "config_path": saved,
                        }))
                        .unwrap_or_default()
                    );
                } else if removed {
                    println!(
                        "Removed {} from {} in {}.",
                        expanded.display(),
                        kind.as_str(),
                        saved.display()
                    );
                } else {
                    println!(
                        "Path {} was not configured under {}.",
                        expanded.display(),
                        kind.as_str()
                    );
                }
                Ok(())
            }
        },

        Command::Connect {
            repos,
            workspace,
            namespace,
            no_service,
            read_token,
        } => {
            let before = load_config(&config_dir).map_err(map_anyhow_error)?;
            let mut cfg = before.clone();
            let is_given = cli.url.is_some() && cli.token.is_some();
            let raw_url = cli.url.or_else(|| cfg.server_url.clone()).ok_or_else(|| {
                CliError::new(
                    E_USAGE,
                    "missing --url <https://traces.example.com>",
                    "Run `tapekeep connect --url <https://host> --token <tk_ing_...> --read-token <tk_rd_...>`.",
                )
            })?;
            let valid = validate_server_url(&raw_url).map_err(map_anyhow_error)?;
            let base_url = valid.as_str().trim_end_matches('/').to_string();
            cfg.switch_server(&state_dir, &base_url, cli.token.is_some())?;
            let old = OldArchive::left_by(&before, &cfg, &state_dir);
            let is_new_border = cfg.send_from != before.send_from;
            let tok = cli
                .token
                .or_else(|| cfg.token.clone())
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .ok_or_else(|| {
                    CliError::new(
                        E_AUTH_REQUIRED,
                        "missing --token <tk_ing_...>",
                        "Mint an ingest token from the archive console or `tapekeepd token mint --scope ingest`.",
                    )
                })?;

            cfg.token = Some(tok.clone());
            let is_told = repos.are_named();
            repos.save_in(&mut cfg);
            let sending = Sending::new(&before, &cfg, is_told);
            let has_person = !json_mode && io::stdin().is_terminal() && io::stdout().is_terminal();
            sending.needs_a_person(has_person)?;
            let http = build_pinned_client().map_err(map_anyhow_error)?;
            let archive = cfg.local_archive.as_deref().filter(|_| !is_given);
            let server = proven_url(&http, &base_url, archive).await?;
            let ready_resp = http
                .get(format!("{server}/readyz"))
                .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
                .send()
                .await
                .map_err(|e| {
                    if untrusted_certificate(&e).is_some() {
                        return send_error(&e);
                    }
                    CliError::new(
                        E_SERVER_UNREACHABLE,
                        format!("could not reach {base_url}/readyz: {e}"),
                        "Check the URL, TLS certificate, VPN/VPC routing, and confirm tapekeepd is running.",
                    )
                })?;
            let _ = check_http_response(ready_resp).await?;

            let me = token_owner(&http, &server, &tok).await?;
            let read_token = read_token
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            if let Some(rt) = &read_token {
                let owner = token_owner(&http, &server, rt).await?;
                if owner["token_scope"] == "ingest" {
                    return Err(CliError::new(
                        E_FORBIDDEN,
                        "--read-token got an upload token (tk_ing_...), which cannot search",
                        "Ask for a second token made with `tapekeepd token mint --scope read`.",
                    ));
                }
            }
            let actor = me
                .get("actor_handle")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let scope = me
                .get("token_scope")
                .and_then(|v| v.as_str())
                .unwrap_or("ingest")
                .to_string();

            // why: a read token from the previous server would only be refused by this one
            if read_token.is_some() || cfg.server_url.as_deref() != Some(base_url.as_str()) {
                cfg.read_token = read_token;
            }
            cfg.server_url = Some(base_url.clone());
            if let Some(name) = namespace {
                cfg.namespace = name;
            }
            for root in workspace {
                if !cfg.workspace_roots.contains(&root) {
                    cfg.workspace_roots.push(root);
                }
            }
            merge_harness_dirs(&mut cfg.harness_dirs, &cli_harness_dirs);
            keep_folders_from_the_shell(&mut cfg);
            let global_ignore = load_global_traceignore(&config_dir).map_err(map_anyhow_error)?;
            let Some(old_chats) = sending.ask(&cfg, &global_ignore, &state_dir)? else {
                return Ok(());
            };
            let saved = save_changes(&config_dir, &before, &cfg, Server::Chosen)?;
            cfg = saved.config;
            let saved = saved.path;
            let older = match &old {
                Some(old) => old.look(&http).await,
                None => None,
            };
            // why: the next step may send chats to the team, and that can't be taken back
            if !json_mode {
                println!("Connected to {base_url} as @{actor} (scope: {scope})");
                let what_goes = what_goes_to(&cfg, &base_url);
                if let Some(older) = &older {
                    println!("{}", older.stays_here(&what_goes));
                } else if is_new_border {
                    println!("What was written before now isn't sent there.\n{what_goes}");
                }
                if let Some(line) = &old_chats.line {
                    println!("{line}");
                }
            }
            explain_namespace(&before, &cfg);

            let redactor = load_redactor(&config_dir, &state_dir)?;
            let collecting = Collecting {
                state_dir: &state_dir,
                redactor: &redactor,
                ignore: &global_ignore,
                http: &http,
                facts: None,
            };
            let resumed = Queue::open(&state_dir, Limits::default())
                .and_then(|mut q| q.resume())
                .map_err(map_anyhow_error)?;
            let collector = collecting
                .start(Limits::default())
                .await
                .map_err(map_anyhow_error)?;
            let collected = match collector {
                Some(mut collector) => Some(
                    collecting
                        .run(
                            &cfg,
                            &mut collector,
                            &mut AmpServer::new(&state_dir, &config_dir, false),
                            |_| (),
                        )
                        .await
                        .map_err(map_anyhow_error)?,
                ),
                None => None,
            };
            let queue =
                QueueStatus::read(&state_dir, &server_id(&cfg)).map_err(map_anyhow_error)?;
            let older_chats = OlderChats::of(&state_dir, &cfg);

            let service_outcome = if no_service || cfg!(windows) {
                None
            } else {
                Some(
                    install_user_services(
                        &ServiceInstallOptions {
                            dry_run: false,
                            enable: true,
                            with_watcher: true,
                            interval_secs: EVERY_SECS,
                            with_local_daemon: false,
                            port: 7620,
                            db_path: None,
                            tapekeepd_bin: None,
                        },
                        &config_dir,
                        &state_dir,
                    )
                    .map_err(map_anyhow_error)?,
                )
            };

            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "connected": true,
                        "actor_handle": actor,
                        "token_scope": scope,
                        "server_url": base_url,
                        "config_path": saved,
                        "capture_all_repos": cfg.capture_all_repos,
                        "allowed_repos": cfg.allowed_repos,
                        "harness_dirs": cfg.harness_dirs,
                        "read_token_saved": cfg.read_token.is_some(),
                        "resumed_auth_chunks": resumed,
                        "already_collecting": collected.is_none(),
                        "events_spooled": collected.as_ref().map_or(0, |c| c.events),
                        "sources_with_events": collected.as_ref().map_or(0, |c| c.logs),
                        "messages_still_being_written": collected.as_ref().map_or(0, |c| c.waiting),
                        "chunks_uploaded": collected.as_ref().map_or(0, |c| c.uploads),
                        "poll_errors": load_last_poll_errors(&state_dir),
                        "closed_folders": load_closed_folders(&state_dir),
                        "queue": queue,
                        "service": service_outcome,
                        "older_sessions": older,
                        "send_from": cfg.send_from,
                        "chats_not_sent": older_chats.count(),
                        "older_chats_sent": old_chats.count,
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!("  Config   : {} (mode 0600)", saved.display());
                println!(
                    "  Search   : {}",
                    if cfg.read_token.is_some() {
                        "ready, read token saved"
                    } else {
                        "needs a read token: tapekeep login --read-token <tk_rd_...>"
                    }
                );
                println!(
                    "  Policy   : {}",
                    if cfg.capture_all_repos {
                        "all discovered repos (honoring .traceignore)".to_string()
                    } else if cfg.allowed_repos.is_empty() {
                        "opt-in allowlist (empty: add --allow-repo <slug> or remove --opt-in-only)"
                            .to_string()
                    } else {
                        format!("opt-in allowlist ({})", cfg.allowed_repos.join(", "))
                    }
                );
                if !cfg.harness_dirs.is_empty() {
                    let extra_count: usize = cfg.harness_dirs.values().map(Vec::len).sum();
                    println!("  Profiles : {extra_count} custom harness dir(s) saved");
                }
                print_import(collected.as_ref(), &queue, &cfg);
                if let Some(line) = older_chats.describe() {
                    let leave = command_to_leave(&cfg, &state_dir, None);
                    println!(
                        "  Not Sent : {line} If some of it isn't in your own archive yet, run `{leave}`, then connect again."
                    );
                }
                print_amp("  Amp      : ", &cfg, &state_dir);
                if let Some(svc) = service_outcome {
                    if svc.enabled {
                        println!(
                            "  Service  : enabled & running ({})",
                            svc.unit_names.join(", ")
                        );
                    } else if svc.written_paths.is_empty() {
                        println!("  Service  : none, {}", svc.enable_note.unwrap_or_default());
                    } else {
                        println!(
                            "  Service  : unit written to {} (auto-enable note: {})",
                            svc.written_paths
                                .iter()
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", "),
                            svc.enable_note
                                .as_deref()
                                .unwrap_or("enable manually with systemctl --user / launchctl")
                        );
                    }
                } else if cfg!(windows) {
                    println!("  Service  : none. {NO_WINDOWS_SERVICE}");
                } else {
                    println!(
                        "  Service  : skipped (--no-service; run `tapekeep watch` or `tapekeep service install --enable`)"
                    );
                }
            }
            Ok(())
        }

        Command::Demo { port, tapekeepd } => {
            if json_mode {
                return Err(CliError::new(
                    E_INVALID_INPUT,
                    "`tapekeep demo` runs an interactive demo server and does not emit JSON",
                    "Run `tapekeep demo` without `--json`.",
                ));
            }
            let (listen_port, fell_back) = resolve_demo_port(port);
            if fell_back {
                eprintln!(
                    "Port {DEFAULT_PORT} is already in use; starting the demo on another open loopback port."
                );
            }
            let daemon_bin = resolve_tapekeepd_bin(tapekeepd);
            let status = ProcessCommand::new(&daemon_bin)
                .args(["demo", "--listen", &format!("127.0.0.1:{listen_port}")])
                .status()
                .map_err(|e| {
                    CliError::new(
                        E_SERVER_UNREACHABLE,
                        format!("could not start '{}' demo: {e}", daemon_bin.display()),
                        "Install both `tapekeep` and `tapekeepd` from the release tarball, or pass --tapekeepd <path>.",
                    )
                })?;
            if !status.success() {
                let hint = match port {
                    Some(p) => format!(
                        "Check whether port {p} is already occupied or omit --port to pick a free loopback port."
                    ),
                    None => "Check that `tapekeepd` is healthy or pass --port <free-port>.".into(),
                };
                return Err(CliError::new(
                    E_INTERNAL,
                    format!("tapekeepd demo exited with status {status}"),
                    hint,
                ));
            }
            Ok(())
        }

        Command::Mcp { action } => match action {
            Some(McpAction::Config {
                client,
                url,
                token_env,
                write,
            }) => {
                let cfg = load_config(&config_dir).unwrap_or_default();
                let target_url = url
                    .or(cli.url)
                    .or(cfg.server_url.clone())
                    .unwrap_or_else(|| "http://127.0.0.1:7620".into());
                let valid = validate_server_url(&target_url).map_err(map_anyhow_error)?;
                let harness = McpClient::parse(&client)?;
                let has_env_token = token_env.is_some();
                let token = TokenSource::choose(
                    token_env,
                    &valid,
                    cfg.server_url.as_deref(),
                    cfg.read_token.is_some(),
                );
                let target_url = valid.as_str().trim_end_matches('/');
                let exe = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.to_str().map(str::to_string))
                    .unwrap_or_else(|| "tapekeep".into());
                let home = home_dir();
                let config_dir_abs =
                    std::path::absolute(&config_dir).unwrap_or_else(|_| config_dir.clone());
                // why: harnesses drop variables such as XDG_CONFIG_HOME when they start the bridge
                let custom_config_dir = (config_dir_abs != home.join(".config/tapekeep"))
                    .then_some(config_dir_abs.as_path());
                let entry = McpEntry::new(harness, &exe, target_url, custom_config_dir, &token)?;
                let dest_path = harness.config_path(&home, |k| std::env::var_os(k));
                let written = write.then(|| entry.write(&dest_path)).transpose()?;
                if written.is_some()
                    && dest_path != harness.config_path(&home, |_| None)
                    && let Err(e) = mcp_config::remember_config(&state_dir, harness, &dest_path)
                {
                    eprintln!(
                        "`tapekeep uninstall` may not find {} later: {e}",
                        dest_path.display()
                    );
                }
                let uses_saved_token = token == TokenSource::Saved;
                if json_mode {
                    let backup = match &written {
                        Some(Written::Updated { backup }) => backup.clone(),
                        Some(Written::Unchanged) | None => None,
                    };
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "client": client,
                            "path": dest_path,
                            "written": written.is_some(),
                            "changed": matches!(written, Some(Written::Updated { .. })),
                            "backup": backup,
                            "uses_saved_token": uses_saved_token,
                            "config": entry.as_json(),
                        }))
                        .unwrap_or_default()
                    );
                    return Ok(());
                }
                let name = harness.display_name();
                match written {
                    None => {
                        println!("# {name} reads this from {}", dest_path.display());
                        println!("{}", entry.snippet()?);
                        println!(
                            "Pass --write to add it for you. The first original is kept as a backup."
                        );
                    }
                    Some(Written::Unchanged) => {
                        println!("{} already has this entry.", dest_path.display());
                    }
                    Some(Written::Updated { backup }) => {
                        println!("Added tapekeep to {}", dest_path.display());
                        if let Some(b) = backup {
                            println!("Your original is kept at {}", b.display());
                        }
                        println!("Restart {name} to load it.");
                        if harness == McpClient::OpenCode {
                            println!(
                                "The first `opencode mcp list` after a start shows no servers. Run it again."
                            );
                        }
                        if harness == McpClient::GeminiCli {
                            println!(
                                "Gemini CLI only starts it in folders you have marked as trusted."
                            );
                        }
                    }
                }
                if uses_saved_token {
                    println!(
                        "It uses the read token saved in {}.",
                        config_dir.join("config.toml").display()
                    );
                } else if !has_env_token {
                    println!(
                        "No read token is saved for {target_url}. Save one, then run this again:\n  tapekeep login --url {target_url} --read-token <tk_rd_...>\nUntil then {name} only connects if it is started with TAPEKEEP_TOKEN set."
                    );
                }
                Ok(())
            }
            None => {
                let mut cfg = load_config(&config_dir).unwrap_or_default();
                if let Some(u) = cli.url {
                    cfg.move_to(&u, cli.token.is_some())?;
                }
                let valid_url = match cfg.server_url {
                    Some(u) => Some(
                        validate_server_url(&u)
                            .map_err(map_anyhow_error)?
                            .as_str()
                            .trim_end_matches('/')
                            .to_string(),
                    ),
                    None => None,
                };
                let remote_token = cli.token.or(cfg.read_token).or(cfg.token);
                let redactor = load_redactor_with_mode(&config_dir, &state_dir, true)?;
                let http = build_pinned_client().map_err(map_anyhow_error)?;
                let fb_url = cfg
                    .feedback_url
                    .unwrap_or_else(|| DEFAULT_FEEDBACK_URL.into());
                let bridge_ctx = onboarding::McpBridgeCtx {
                    http: &http,
                    remote_url: valid_url.as_deref(),
                    remote_token: remote_token.as_deref(),
                    local_archive: cfg.local_archive.as_deref(),
                    feedback_enabled: cfg.feedback_enabled,
                    feedback_url: &fb_url,
                    redactor: &redactor,
                };
                run_stdio_mcp_bridge(&bridge_ctx).await
            }
        },

        Command::Feedback { action } => match action {
            FeedbackAction::Enable => {
                let before = load_config(&config_dir).map_err(map_anyhow_error)?;
                let mut cfg = before.clone();
                cfg.feedback_enabled = true;
                let saved = save_changes(&config_dir, &before, &cfg, Server::AsSaved)?.path;
                if json_mode {
                    println!(
                        "{}",
                        serde_json::json!({ "feedback_enabled": true, "config": saved })
                    );
                } else {
                    println!(
                        "Enabled opt-in client-side feedback reporting in {}.",
                        saved.display()
                    );
                }
                Ok(())
            }
            FeedbackAction::Disable => {
                let before = load_config(&config_dir).map_err(map_anyhow_error)?;
                let mut cfg = before.clone();
                cfg.feedback_enabled = false;
                let saved = save_changes(&config_dir, &before, &cfg, Server::AsSaved)?.path;
                if json_mode {
                    println!(
                        "{}",
                        serde_json::json!({ "feedback_enabled": false, "config": saved })
                    );
                } else {
                    println!(
                        "Disabled client-side feedback reporting in {}.",
                        saved.display()
                    );
                }
                Ok(())
            }
            FeedbackAction::Status => {
                let cfg = load_config(&config_dir).unwrap_or_default();
                let url = cfg
                    .feedback_url
                    .unwrap_or_else(|| DEFAULT_FEEDBACK_URL.into());
                if json_mode {
                    println!(
                        "{}",
                        serde_json::json!({ "feedback_enabled": cfg.feedback_enabled, "feedback_url": url })
                    );
                } else {
                    println!(
                        "Feedback reporting : {} (default: disabled)",
                        if cfg.feedback_enabled {
                            "enabled"
                        } else {
                            "disabled"
                        }
                    );
                    println!("Endpoint           : {url}");
                }
                Ok(())
            }
            FeedbackAction::Send {
                category,
                summary,
                repro,
                error_code,
                dry_run,
                send,
                feedback_url,
            } => {
                let cfg = load_config(&config_dir).unwrap_or_default();
                let cat = FeedbackCategory::parse_str(&category).ok_or_else(|| {
                    CliError::new(
                        E_INVALID_INPUT,
                        format!("invalid feedback category '{category}'"),
                        "Use one of: bug, ux, docs, perf, security, other.",
                    )
                })?;
                if !dry_run && !cfg.feedback_enabled && !send {
                    return Err(CliError::new(
                        E_FEEDBACK_DISABLED,
                        "client-side feedback reporting is disabled by default",
                        "Run `tapekeep feedback send --summary \"...\" --dry-run` to inspect the redacted payload, then opt in with `tapekeep feedback enable` or pass `--send`.",
                    ));
                }
                let redactor = load_redactor_with_mode(&config_dir, &state_dir, true)?;
                let payload =
                    build_redacted_feedback(&redactor, cat, &summary, &repro, error_code, "")?;
                if dry_run {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "dry_run": true,
                            "payload": payload,
                        }))
                        .unwrap_or_default()
                    );
                    return Ok(());
                }
                let raw_url = feedback_url
                    .or(cfg.feedback_url)
                    .unwrap_or_else(|| DEFAULT_FEEDBACK_URL.into());
                let valid = validate_server_url(&raw_url).map_err(map_anyhow_error)?;
                let http = build_pinned_client().map_err(map_anyhow_error)?;
                let resp = submit_feedback(&http, valid.as_str(), &payload).await?;
                if json_mode {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&resp).unwrap_or_default()
                    );
                } else {
                    println!("Redacted feedback report accepted by {}.", valid.as_str());
                }
                Ok(())
            }
        },

        Command::Doctor { bundle } => {
            let cfg = load_config(&config_dir).unwrap_or_default();
            let redactor_res = load_redactor_with_mode(&config_dir, &state_dir, true);
            let redactor_ok = redactor_res.is_ok();
            let places = build_discovery_config(
                &cfg.workspace_roots,
                &[],
                &cfg.harness_dirs,
                &cli_harness_dirs,
            );
            let disc = discover_all(&places);
            let mut queue = QueueStatus::read(&state_dir, &server_id(&cfg));
            let mut poll_errors = load_last_poll_errors(&state_dir);
            let mut closed = load_closed_folders(&state_dir);
            let ignore = load_global_traceignore(&config_dir).map_err(map_anyhow_error)?;
            let mut closed_now = ClosedLogs::default();
            closed_now.look_for_places(&disc, &ignore);
            closed_now.look_for_files(&disc, &ignore);
            closed_logs::without_places(&mut poll_errors, &mut closed);
            poll_errors.extend(closed_now.errors());
            closed.splice(0..0, closed_now.by_command(&state_dir, &places.home_dir));
            if bundle && let Ok(ref red) = redactor_res {
                for err in &mut poll_errors {
                    err.path = onboarding::scrub_feedback_text(red, &err.path);
                    err.error = onboarding::scrub_feedback_text(red, &err.error);
                }
                for c in &mut closed {
                    c.folder = onboarding::scrub_feedback_text(red, &c.folder);
                    c.to_open = None;
                }
                for r in queue.iter_mut().flat_map(|q| &mut q.refused) {
                    r.path = onboarding::scrub_feedback_text(red, &r.path);
                    r.reason = onboarding::scrub_feedback_text(red, &r.reason);
                }
            }
            let url = cli.url.or(cfg.server_url.clone());
            let mut server_ready = false;
            let mut server_protocol: Option<String> = None;
            if let Some(ref u) = url
                && let Ok(valid) = validate_server_url(u)
                && let Ok(http) = build_pinned_client()
                && let Ok(resp) = http
                    .get(format!("{}/readyz", valid.as_str().trim_end_matches('/')))
                    .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
                    .send()
                    .await
            {
                server_ready = resp.status().is_success();
                server_protocol = resp
                    .headers()
                    .get("x-tapekeep-protocol")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
            }
            let report = serde_json::json!({
                "client": "tapekeep",
                "version": env!("CARGO_PKG_VERSION"),
                "protocol_version": PROTOCOL_VERSION,
                "os_arch": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
                "redactor_version": REDACTOR_VERSION,
                "redactor_ok": redactor_ok,
                "discovered_sources": disc.sources.len(),
                "custom_harness_dirs_count": cfg.harness_dirs.values().map(Vec::len).sum::<usize>(),
                "capture_all_repos": cfg.capture_all_repos,
                "allowed_repos_count": cfg.allowed_repos.len(),
                "feedback_enabled": cfg.feedback_enabled,
                "token_configured": cli.token.is_some() || cfg.token.is_some(),
                "server_configured": url.is_some(),
                "server_ready": server_ready,
                "recording": background::is_recording(&state_dir),
                "server_protocol": server_protocol,
                "queue": queue.as_ref().ok(),
                "queue_error": queue.as_ref().err().map(ToString::to_string),
                "last_poll_errors": poll_errors,
                "closed_folders": closed,
            });
            if json_mode || bundle {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!(
                    "tapekeep doctor (v{}, protocol {}, {}-{})",
                    env!("CARGO_PKG_VERSION"),
                    PROTOCOL_VERSION,
                    std::env::consts::OS,
                    std::env::consts::ARCH
                );
                println!(
                    "  Redactor         : {}",
                    if redactor_ok {
                        "ok (fail-closed)"
                    } else {
                        "FAILED"
                    }
                );
                println!("  Discovered files : {}", disc.sources.len());
                println!("  Capture policy   : {}", describe_capture_policy(&cfg));
                println!(
                    "  Server ready     : {}",
                    if server_ready { "yes" } else { "no" }
                );
                println!(
                    "  Recording        : {}",
                    background::describe(&cfg, &state_dir)
                );
                match &queue {
                    Ok(q) => {
                        print_missing("  Archive          : ", q, poll_errors.len(), &closed);
                    }
                    Err(e) => println!("  Archive          : cannot read the upload queue: {e}"),
                }
                println!("  Poll errors      : {}", poll_errors.len());
                for pe in poll_errors.iter().take(5) {
                    let line = format!("    - [{}] {}: {}", pe.harness, pe.path, pe.error);
                    println!("{}", for_reader(&line));
                }
                println!(
                    "  Feedback opt-in  : {}",
                    if cfg.feedback_enabled {
                        "enabled"
                    } else {
                        "disabled (default)"
                    }
                );
            }
            Ok(())
        }

        Command::Completions { shell } => {
            if json_mode {
                return Err(CliError::new(
                    E_INVALID_INPUT,
                    "`tapekeep completions` prints a shell completion script, not JSON",
                    "Run `tapekeep completions <shell>` without `--json`.",
                ));
            }
            let script = render_completions(&shell)?;
            let _ = write!(io::stdout(), "{script}");
            Ok(())
        }

        Command::Down => {
            let stopped_services = stop_user_services(&config_dir);
            let unreached = unreached_services(&config_dir);
            let watcher = background::stop_detached(&state_dir).await;
            let stopped_pid = stop_local_server(&config_dir, &state_dir).await?;
            let watcher = watcher?.map(|w| w.pid);
            self_update::forget_stopped_server(&state_dir);
            if !unreached.is_empty() {
                eprintln!("{}", service_manager::GOES_ON);
                eprintln!("{}", when_they_start_again(&unreached));
            }
            let cfg = load_config(&config_dir).unwrap_or_default();
            let goes_on = unreached.is_empty()
                && background::goes_on_in_a_window(&cfg, &state_dir, &stopped_services);
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "stopped_services": stopped_services,
                        "stopped_local_daemon_pid": stopped_pid,
                        "stopped_watcher_pid": watcher,
                        "recording_in_another_window": goes_on,
                    }))
                    .unwrap_or_default()
                );
            } else if stopped_services.is_empty() && stopped_pid.is_none() && watcher.is_none() {
                if !unreached.is_empty() {
                    return Ok(());
                }
                println!("No running Tapekeep background daemon or user services found.");
            } else {
                if !stopped_services.is_empty() {
                    println!("Stopped user service(s): {}", stopped_services.join(", "));
                    println!("{}", when_they_start_again(&stopped_services));
                }
                if let Some(pid) = watcher {
                    println!("Stopped recording in the background (pid {pid}).");
                }
                if let Some(pid) = stopped_pid {
                    println!("Stopped local tapekeepd daemon (pid {pid}).");
                }
            }
            if goes_on && !json_mode {
                println!(
                    "`tapekeep watch` is still open in another window. It keeps reading new chats, and they reach the archive when it runs again. To stop that too, press Ctrl+C there."
                );
            }
            Ok(())
        }

        Command::Update {
            check,
            auto,
            in_service,
        } => {
            let update = self_update::Update {
                config_dir: &config_dir,
                state_dir: &state_dir,
                json: json_mode,
                in_service,
            };
            match auto {
                Some(auto) => update.set_auto(auto).await,
                None => update.run(check).await,
            }
        }

        Command::Uninstall {
            purge_data,
            dry_run,
        } => {
            let home = std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map_or_else(|| PathBuf::from("."), PathBuf::from);
            let exe = std::env::current_exe().unwrap_or_default();
            let mut job = uninstall::Uninstaller {
                home: &home,
                exe: &exe,
                dry_run,
                report: uninstall::Report::default(),
            };
            job.services(&installed_user_service_paths(&config_dir));
            let (watcher, stopped_pid) = if !dry_run && uninstall::state_is_ours(&state_dir) {
                let watcher = background::stop_detached(&state_dir).await?;
                let server = stop_local_server(&config_dir, &state_dir).await?;
                (watcher.map(|w| w.pid), server)
            } else {
                (None, None)
            };
            job.completions();
            job.mcp_entries(&state_dir, |name| std::env::var_os(name));
            job.binaries();
            if purge_data {
                job.purge(&config_dir, &state_dir);
            }
            let uninstall::Report {
                removed,
                kept,
                mcp_backups,
            } = job.report;
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "dry_run": dry_run,
                        "purge_data": purge_data,
                        "stopped_local_daemon_pid": stopped_pid,
                        "stopped_watcher_pid": watcher,
                        "paths": removed,
                        "kept": kept,
                        "mcp_backups": mcp_backups,
                    }))
                    .unwrap_or_default()
                );
            } else {
                if let Some(pid) = watcher {
                    println!("Stopped recording in the background (pid {pid}).");
                }
                if let Some(pid) = stopped_pid {
                    println!("Stopped local tapekeepd daemon (pid {pid}).");
                }
                for k in &kept {
                    eprintln!("Kept: {} ({})", k.path, k.reason);
                }
                if removed.is_empty() && kept.is_empty() {
                    println!(
                        "No installed Tapekeep binaries, completions, service units, or MCP entries found."
                    );
                } else {
                    let verb = if dry_run { "Would remove" } else { "Removed" };
                    for p in &removed {
                        println!("{verb}: {p}");
                    }
                    if !purge_data {
                        println!(
                            "Your settings and your archive are kept in {} and {}. To delete them too, delete these two folders.",
                            config_dir.display(),
                            state_dir.display()
                        );
                    }
                }
            }
            if !json_mode {
                for backup in &mcp_backups {
                    println!(
                        "Your MCP config from before Tapekeep is still in {backup}. Delete it if you don't need it."
                    );
                }
            }
            if !kept.is_empty() {
                return Err(CliError::new(
                    E_INTERNAL,
                    "some files were kept",
                    "The reason stands beside each of them. Delete them yourself if you want them gone.",
                ));
            }
            Ok(())
        }

        Command::Search {
            words,
            query,
            harness,
            repo,
            has_error,
            limit,
        } => {
            let http = build_pinned_client().map_err(map_anyhow_error)?;
            let (url, tok) =
                resolve_remote_for_read(&http, &config_dir, cli.url, cli.token).await?;
            let probe_more = !json_mode && (1..MAX_SEARCH_LIST_LIMIT).contains(&limit);
            let request_limit = if probe_more { limit + 1 } else { limit };
            let mut req_url =
                Url::parse(&format!("{url}/v1/sessions")).map_err(map_anyhow_error)?;
            {
                let mut qp = req_url.query_pairs_mut();
                qp.append_pair("limit", &request_limit.to_string());
                if let Some(q) = search_text(&words, query) {
                    qp.append_pair("q", &q);
                }
                if let Some(ref h) = harness {
                    qp.append_pair("harness", h);
                }
                if let Some(ref r) = repo {
                    qp.append_pair("repo", r);
                }
                if has_error {
                    qp.append_pair("has_error", "true");
                }
            }
            let resp = http
                .get(req_url)
                .bearer_auth(&tok)
                .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
                .send()
                .await
                .map_err(|e| send_error(&e))?;
            let resp = check_http_response(resp).await?;
            let mut body: serde_json::Value = resp.json().await.map_err(map_anyhow_error)?;
            let has_more = if let Some(rows) = body.as_array_mut() {
                if probe_more && rows.len() > limit as usize {
                    rows.truncate(limit as usize);
                    true
                } else {
                    !json_mode && limit == MAX_SEARCH_LIST_LIMIT && rows.len() >= limit as usize
                }
            } else {
                false
            };
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&body).unwrap_or_default()
                );
            } else {
                let shown = match Window::of_a_person() {
                    Some(window) => window.search(&body, has_more),
                    None => for_reader(&format_search_table_with_more(&body, has_more)),
                };
                print!("{shown}");
                if body.as_array().is_some_and(Vec::is_empty)
                    && let Some(ref requested_repo) = repo
                {
                    let suggestions =
                        suggest_matching_repos(&http, &url, &tok, requested_repo).await;
                    if !suggestions.is_empty() {
                        println!("{}", format_repo_hint(requested_repo, &suggestions));
                    }
                }
            }
            Ok(())
        }

        Command::Show {
            session_uid,
            raw,
            all,
        } => {
            let http = build_pinned_client().map_err(map_anyhow_error)?;
            let (url, tok) =
                resolve_remote_for_read(&http, &config_dir, cli.url, cli.token).await?;
            let mut body = serde_json::Value::Null;
            let mut loaded = 0usize;
            loop {
                let mut page_url =
                    Url::parse(&format!("{url}/v1/sessions/{session_uid}?raw={raw}&limit={SHOW_EVENTS_PER_REQUEST}&offset={loaded}"))
                        .map_err(map_anyhow_error)?;
                // why: a server from before `after` ignores it and still needs the offset
                if let Some(uid) = body["events"]
                    .as_array()
                    .and_then(|all| all.last()?["event_uid"].as_str())
                {
                    page_url.query_pairs_mut().append_pair("after", uid);
                }
                let resp = http
                    .get(page_url)
                    .bearer_auth(&tok)
                    .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
                    .send()
                    .await
                    .map_err(|e| send_error(&e))?;
                let resp = check_http_response(resp).await?;
                let page: serde_json::Value = resp.json().await.map_err(map_anyhow_error)?;
                let got = append_session_page(&mut body, page);
                loaded += got;
                if got < SHOW_EVENTS_PER_REQUEST {
                    break;
                }
            }
            let family_url = Url::parse(&format!("{url}/v1/sessions/{session_uid}/family"))
                .map_err(map_anyhow_error)?;
            let resp = http
                .get(family_url)
                .bearer_auth(&tok)
                .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
                .send()
                .await
                .map_err(|e| send_error(&e))?;
            // why: a server from before sub-agents were linked does not know this address
            if resp.status().as_u16() != 404 {
                let resp = check_http_response(resp).await?;
                body["family"] = resp.json().await.map_err(map_anyhow_error)?;
            }
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&body).unwrap_or_default()
                );
            } else {
                let shown = format_session_detail(&body, raw, all);
                print!("{}", for_reader(&shown));
            }
            Ok(())
        }

        Command::Failures {
            repo,
            harness,
            limit,
        } => {
            let http = build_pinned_client().map_err(map_anyhow_error)?;
            let (url, tok) =
                resolve_remote_for_read(&http, &config_dir, cli.url, cli.token).await?;
            let mut req_url =
                Url::parse(&format!("{url}/v1/failures")).map_err(map_anyhow_error)?;
            {
                let mut qp = req_url.query_pairs_mut();
                qp.append_pair("limit", &limit.to_string());
                if let Some(r) = repo {
                    qp.append_pair("repo", &r);
                }
                if let Some(h) = harness {
                    qp.append_pair("harness", &h);
                }
            }
            let resp = http
                .get(req_url)
                .bearer_auth(tok)
                .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
                .send()
                .await
                .map_err(|e| send_error(&e))?;
            let resp = check_http_response(resp).await?;
            let body: serde_json::Value = resp.json().await.map_err(map_anyhow_error)?;
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&body).unwrap_or_default()
                );
            } else {
                let shown = match Window::of_a_person() {
                    Some(window) => window.failures(&body),
                    None => for_reader(&format_failures_table(&body)),
                };
                print!("{shown}");
            }
            Ok(())
        }

        Command::Observability(command) => {
            let http = build_pinned_client().map_err(map_anyhow_error)?;
            let token = cli
                .token
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty());
            let read_override = command.read_override();
            let (url, cfg) = resolve_remote_config(
                &http,
                &config_dir,
                cli.url,
                token.is_some() || read_override.is_some(),
            )
            .await?;
            let api = v2_obs::Api::new(http, &url, cfg, token, read_override, json_mode)?;
            command.execute(&api, &config_dir, &state_dir).await
        }

        Command::Stats => {
            let http = build_pinned_client().map_err(map_anyhow_error)?;
            let (url, tok) =
                resolve_remote_for_read(&http, &config_dir, cli.url, cli.token).await?;
            let resp = http
                .get(format!("{url}/v1/stats"))
                .bearer_auth(tok)
                .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
                .send()
                .await
                .map_err(|e| send_error(&e))?;
            let resp = check_http_response(resp).await?;
            let body: serde_json::Value = resp.json().await.map_err(map_anyhow_error)?;
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&body).unwrap_or_default()
                );
            } else {
                let shown = match Window::of_a_person() {
                    Some(window) => window.stats(&body),
                    None => for_reader(&format_stats_report(&body)),
                };
                print!("{shown}");
            }
            Ok(())
        }

        Command::Export {
            format,
            repo,
            harness,
            has_error,
            out,
        } => {
            let to_stdout = out == Path::new("-");
            if to_stdout && json_mode {
                return Err(CliError::new(
                    E_INVALID_INPUT,
                    "`tapekeep export --out -` writes the export stream to stdout and cannot be combined with `--json`",
                    "Pass a file path to `--out <path>` when using `--json`, or omit `--json` to stream the export to stdout.",
                ));
            }
            let http = build_pinned_client().map_err(map_anyhow_error)?;
            let (url, tok) =
                resolve_remote_for_read(&http, &config_dir, cli.url, cli.token).await?;
            let mut req_url = Url::parse(&format!("{url}/v1/export")).map_err(map_anyhow_error)?;
            {
                let mut qp = req_url.query_pairs_mut();
                qp.append_pair("format", &format);
                if let Some(ref r) = repo {
                    qp.append_pair("repo", r);
                }
                if let Some(ref h) = harness {
                    qp.append_pair("harness", h);
                }
                if has_error {
                    qp.append_pair("has_error", "true");
                }
            }
            let resp = http
                .get(req_url)
                .bearer_auth(&tok)
                .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
                .header("te", "trailers")
                .send()
                .await
                .map_err(|e| send_error(&e))?;
            let resp = check_http_response(resp).await?;
            let count_in = |headers: &HeaderMap| -> Option<u64> {
                let count = headers.get(DAMAGED_ENTRIES_HEADER)?.to_str().ok()?;
                count.parse().ok()
            };
            let at_the_start = count_in(resp.headers());
            let body = Body::from(resp).collect().await;
            let body = body.map_err(map_anyhow_error)?;
            let damaged = body.trailers().and_then(count_in).or(at_the_start);
            let bytes = body.to_bytes();
            if to_stdout {
                let mut stdout = io::stdout().lock();
                let written = stdout.write_all(&bytes).and_then(|()| stdout.flush());
                if let Some(err) = print_failed(&written) {
                    return Err(CliError::new(
                        E_INTERNAL,
                        format!("could not write the export to stdout: {err}"),
                        "Check that stdout is writable, or pass --out <file>.",
                    ));
                }
            } else {
                if let Some(parent) = out.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent).map_err(|e| export_file_error(&out, &e))?;
                }
                write_private_file(&out, &bytes).map_err(|e| export_file_error(&out, &e))?;
                if json_mode {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "format": format,
                            "bytes": bytes.len(),
                            "path": out,
                            "damaged_entries": damaged,
                        }))
                        .unwrap_or_default()
                    );
                } else {
                    println!(
                        "Exported {} bytes ({format}) to {}",
                        bytes.len(),
                        out.display()
                    );
                }
            }
            if !json_mode && let Some(ref requested_repo) = repo {
                let empty_export = if bytes.is_empty() {
                    true
                } else if matches!(format.as_str(), "parquet" | "raw-bundle" | "raw") {
                    repo_filter_has_zero_sessions(
                        &http,
                        &url,
                        &tok,
                        requested_repo,
                        harness.as_deref(),
                        has_error,
                    )
                    .await
                } else {
                    false
                };
                if empty_export {
                    let suggestions =
                        suggest_matching_repos(&http, &url, &tok, requested_repo).await;
                    if !suggestions.is_empty() {
                        eprintln!("{}", format_repo_hint(requested_repo, &suggestions));
                    }
                }
            }
            match damaged {
                None | Some(0) => Ok(()),
                Some(count) => Err(CliError::new(
                    E_DAMAGED_ENTRIES,
                    match count {
                        1 => "1 entry in this export can't be read. It is damaged in the archive"
                            .into(),
                        _ => format!(
                            "{count} entries in this export can't be read. They are damaged in the archive"
                        ),
                    },
                    if to_stdout {
                        "Everything else was written to stdout, which also names each damaged entry. If you have a backup of the archive, `tapekeepd restore` brings them back."
                    } else {
                        "Everything else is in the file, which also names each damaged entry. If you have a backup of the archive, `tapekeepd restore` brings them back."
                    },
                )),
            }
        }

        other => run_legacy_commands(
            other,
            cli.url,
            cli.token,
            &cli_harness_dirs,
            json_mode,
            &config_dir,
            &state_dir,
        )
        .await
        .map_err(|e| e.downcast().unwrap_or_else(map_anyhow_error)),
    }
}

struct LegacyFlags {
    url: Option<String>,
    token: Option<String>,
}

async fn run_legacy_commands(
    cmd: Command,
    cli_url: Option<String>,
    cli_token: Option<String>,
    cli_harness_dirs: &BTreeMap<String, Vec<PathBuf>>,
    json_mode: bool,
    config_dir: &Path,
    state_dir: &Path,
) -> Result<()> {
    let config_dir = config_dir.to_path_buf();
    let state_dir = state_dir.to_path_buf();
    let cli = LegacyFlags {
        url: cli_url,
        token: cli_token,
    };
    match cmd {
        Command::Setup(_)
        | Command::Hello { .. }
        | Command::Discover { .. }
        | Command::Audit { .. }
        | Command::Harnesses { .. }
        | Command::Amp { .. }
        | Command::Connect { .. }
        | Command::Down
        | Command::Demo { .. }
        | Command::Mcp { .. }
        | Command::Feedback { .. }
        | Command::Doctor { .. }
        | Command::Completions { .. }
        | Command::Uninstall { .. }
        | Command::Update { .. }
        | Command::Search { .. }
        | Command::Show { .. }
        | Command::Failures { .. }
        | Command::Observability(_)
        | Command::Stats
        | Command::Export { .. } => {}

        Command::Preview {
            harness,
            limit,
            workspace,
        } => {
            let redactor = load_redactor_with_mode(&config_dir, &state_dir, true)?;
            let global_ignore = load_global_traceignore(&config_dir)?;
            let saved = load_config(&config_dir).unwrap_or_default();
            let report = discover_all(&build_discovery_config(
                &saved.workspace_roots,
                &workspace,
                &saved.harness_dirs,
                cli_harness_dirs,
            ));
            let mut scanned = 0usize;
            let mut total_events = 0usize;
            let mut total_hits = 0usize;

            let mut report_rows = Vec::new();
            macro_rules! say {
                ($($arg:tt)*) => { if !json_mode { println!("{}", for_reader(&format_args!($($arg)*).to_string())) } };
            }
            say!(
                "Tapekeep dry-run redaction preview (redactor v{}, ruleset {}...)",
                REDACTOR_VERSION,
                &redactor.ruleset_sha256()[..12]
            );
            say!("Zero network sockets opened. Zero checkpoints written.\n");

            for src in report.sources {
                if src.tier == AdapterTier::Tier3UnsupportedPassive {
                    say!(
                        "[SKIP {}] {}: {}",
                        src.harness.as_str(),
                        src.path.display(),
                        src.note
                    );
                    report_rows.push(serde_json::json!({
                        "harness": src.harness.as_str(), "path": src.path, "status": "unsupported", "note": src.note
                    }));
                    continue;
                }
                if let Some(ref want) = harness
                    && src.harness.as_str() != want
                {
                    continue;
                }
                if global_ignore.is_ignored(&src.path.to_string_lossy()) {
                    say!("[IGNORED .traceignore] {}", src.path.display());
                    report_rows.push(serde_json::json!({
                        "harness": src.harness.as_str(), "path": src.path, "status": "ignored"
                    }));
                    continue;
                }
                if scanned >= limit {
                    break;
                }
                let Some(adapter) = adapter_for(src.harness) else {
                    continue;
                };
                match adapter.poll_incremental("preview", &src, None) {
                    Ok(mut out) => {
                        let found = out.events.len();
                        out.hold_back(&src, None);
                        if found > 0 && out.events.is_empty() && !out.more {
                            say!("[IGNORED .traceignore] {}", src.path.display());
                            continue;
                        }
                        scanned += 1;
                        let mut events = 0;
                        let mut file_hits = Vec::new();
                        let mut counts = BTreeMap::new();
                        loop {
                            events += out.events.len();
                            for ev in &mut out.events {
                                let (c, hits) = redactor.scrub_event(ev, true)?;
                                for (k, v) in c {
                                    *counts.entry(k).or_insert(0) += v;
                                }
                                file_hits.extend(hits);
                            }
                            if !out.more {
                                break;
                            }
                            let position = out.next_checkpoint;
                            out = adapter.poll_incremental("preview", &src, position.as_ref())?;
                            out.hold_back(&src, None);
                        }
                        total_events += events;
                        total_hits += file_hits.len();
                        say!(
                            "[INCLUDE {}] {} ({} events, {} redactions)",
                            src.harness.as_str(),
                            src.path.display(),
                            events,
                            counts.values().sum::<u64>()
                        );
                        report_rows.push(serde_json::json!({
                            "harness": src.harness.as_str(),
                            "path": src.path,
                            "status": "included",
                            "events": events,
                            "redactions": counts,
                        }));
                        for h in file_hits.iter().take(5) {
                            say!("  - {}  ->  + {}", h.preview_before, h.placeholder);
                        }
                    }
                    Err(e) => {
                        report_rows.push(serde_json::json!({
                        "harness": src.harness.as_str(), "path": src.path, "status": "unreadable", "error": e.to_string()
                    }));
                        say!(
                            "[WARN {}] {}: {e}",
                            src.harness.as_str(),
                            src.path.display()
                        );
                    }
                }
            }
            say!(
                "\nPreview summary: {scanned} source(s) checked, {total_events} events parsed, {total_hits} secret spans scrubbed."
            );
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "redactor_version": REDACTOR_VERSION,
                        "ruleset_sha256": redactor.ruleset_sha256(),
                        "sources_checked": scanned,
                        "events": total_events,
                        "secret_spans": total_hits,
                        "sources": report_rows,
                    }))?
                );
            }
        }

        Command::Init {
            all_repos,
            allow_repo,
            workspace,
            namespace,
        } => {
            let before = load_config(&config_dir)?;
            let mut cfg = before.clone();
            if let Some(u) = cli.url {
                cfg.switch_server(&state_dir, &u, cli.token.is_some())?;
            }
            if let Some(t) = cli.token {
                cfg.token = Some(t);
            }
            if let Some(name) = namespace {
                cfg.namespace = name;
            }
            if all_repos {
                cfg.capture_all_repos = true;
            } else if !allow_repo.is_empty() {
                cfg.capture_all_repos = false;
            }
            if !allow_repo.is_empty() {
                cfg.allowed_repos = allow_repo;
            }
            if !workspace.is_empty() {
                cfg.workspace_roots = workspace;
            }
            merge_harness_dirs(&mut cfg.harness_dirs, cli_harness_dirs);
            let saved = save_changes(&config_dir, &before, &cfg, Server::Chosen)?;
            cfg = saved.config;
            let saved = saved.path;
            explain_namespace(&before, &cfg);
            let _ = load_redactor(&config_dir, &state_dir)?;
            let ignore = load_global_traceignore(&config_dir)?;
            // why: init never sends every repo without --all-repos, and that is the yes
            let sending = Sending::new(&before, &cfg, true);
            let old_chats = sending.ask(&cfg, &ignore, &state_dir)?;
            let older_note = old_chats.and_then(|old| old.line);
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "config_path": saved,
                        "namespace": cfg.namespace,
                        "capture_all_repos": cfg.capture_all_repos,
                        "allowed_repos": cfg.allowed_repos,
                        "workspace_roots": cfg.workspace_roots,
                        "server_url": cfg.server_url,
                        "older_chats_note": older_note,
                    }))?
                );
            } else {
                println!(
                    "Initialized Tapekeep config at {} (mode 0600).",
                    saved.display()
                );
                println!(
                    "Capture policy: {}",
                    if cfg.capture_all_repos {
                        "all discovered repos (honoring .traceignore)".to_string()
                    } else if cfg.allowed_repos.is_empty() {
                        "explicit opt-in allowlist (currently empty: pass --allow-repo <slug> or --all-repos)".to_string()
                    } else {
                        format!("opt-in allowlist: {}", cfg.allowed_repos.join(", "))
                    }
                );
                if let Some(line) = older_note {
                    println!("{line}");
                }
            }
        }

        Command::Watch {
            once,
            interval_secs,
            max_spool_mb,
            overflow,
            all_repos,
            workspace,
            otlp_listen,
        } => {
            if json_mode && !once {
                return Err(CliError::new(
                    E_INVALID_INPUT,
                    "`tapekeep watch` runs continuously and cannot print one JSON value",
                    "Run `tapekeep watch` without `--json`, or use `tapekeep watch --once --json` / `tapekeep up --json`.",
                )
                .into());
            }
            let registered = match StartedBy::of_this_process() {
                StartedBy::Up if !once => {
                    Some(background::Registered::take(&state_dir, interval_secs).await?)
                }
                _ => None,
            };
            let listening = otlp_rx::listen(otlp_listen).await?;
            // why: a change after this moment, while this program still starts, must not look old
            let mut last_cfg_mtime = config_file_mtime(&config_dir);
            let mut cfg = load_config(&config_dir)?;
            if let Some(u) = cli.url {
                cfg.switch_server(&state_dir, &u, cli.token.is_some())?;
            }
            if let Some(t) = cli.token {
                cfg.token = Some(t);
            }
            if all_repos {
                cfg.capture_all_repos = true;
            }
            let all_repos_on = all_repos.then(|| server_id(&cfg));
            for root in workspace {
                if !cfg.workspace_roots.contains(&root) {
                    cfg.workspace_roots.push(root);
                }
            }
            merge_harness_dirs(&mut cfg.harness_dirs, cli_harness_dirs);
            if !cfg.capture_all_repos && cfg.allowed_repos.is_empty() {
                eprintln!(
                    "tapekeep watch: WARNING: capture_all_repos is false and allowed_repos is empty; 0 traces will be spooled. Run `tapekeep connect --url ... --token ...`, `tapekeep init --all-repos`, or pass `--all-repos`."
                );
            }
            let overflow_policy = match overflow.as_str() {
                "backpressure-pause" => OverflowPolicy::BackpressurePause,
                "drop-oldest" => OverflowPolicy::DropOldest,
                other => bail!(
                    "invalid --overflow '{other}' (expected backpressure-pause or drop-oldest)"
                ),
            };

            let redactor = Arc::new(load_redactor(&config_dir, &state_dir)?);
            let global_ignore = load_global_traceignore(&config_dir)?;
            let limits = Limits {
                max_bytes: max_spool_mb.saturating_mul(1024 * 1024),
                when_full: overflow_policy,
            };
            let http = build_pinned_client()?;

            let otlp_task = if let Some(listening) = listening {
                let bound = listening.address;
                eprintln!(
                    "tapekeep watch: OTLP HTTP receiver listening on http://{bound} (POST /v1/logs, /v1/traces, /v1/metrics, /v1/events)"
                );
                let receiver = otlp_rx::OtlpReceiver {
                    client_id: cfg.client_id.clone(),
                    host_label: cfg.host_label.clone(),
                    settings: Arc::new(Mutex::new(capture_settings(&cfg))),
                    redactor: Arc::clone(&redactor),
                    queue: Arc::new(Mutex::new(Queue::open(&state_dir, limits)?)),
                    memory: Arc::default(),
                };
                Some(otlp_rx::Serving::start(listening, receiver))
            } else {
                None
            };

            let collecting = Collecting {
                state_dir: &state_dir,
                redactor: &redactor,
                ignore: &global_ignore,
                http: &http,
                facts: None,
            };
            if once {
                let Some(mut collector) = collecting.start(limits).await? else {
                    bail!(
                        "another Tapekeep is already collecting; `tapekeep status` shows how far it is"
                    );
                };
                let mut amp = AmpServer::new(&state_dir, &config_dir, true);
                let collected = collecting
                    .run(&cfg, &mut collector, &mut amp, |_| ())
                    .await?;
                if json_mode {
                    let queue = QueueStatus::read(&state_dir, &server_id(&cfg))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "completed": true,
                            "events": collected.events,
                            "logs": collected.logs,
                            "still_being_written": collected.waiting,
                            "errors": collected.errors,
                            "closed_folders": collected.closed,
                            "without_folder": collected.without_folder,
                            "queue": queue,
                        }))?
                    );
                } else if let Some(line) = still_being_written(collected.waiting) {
                    eprintln!("tapekeep: {line}");
                }
            } else {
                if cfg.amp_chats.is_none() && amp::ready().is_some() {
                    eprintln!("tapekeep watch: Amp: {}", amp::NOT_ANSWERED);
                }
                let mut updates = self_update::Watcher::new(&config_dir, &state_dir);
                collecting
                    .keep_watching(
                        &mut cfg,
                        limits,
                        Duration::from_secs(interval_secs.max(1)),
                        (None, AmpServer::new(&state_dir, &config_dir, false)),
                        |cfg| {
                            refresh_live_watch_config(
                                &config_dir,
                                cfg,
                                all_repos_on.as_deref(),
                                cli_harness_dirs,
                                &mut last_cfg_mtime,
                            );
                            if let Some(serving) = &otlp_task {
                                serving.take_over(capture_settings(cfg));
                            }
                            updates.go_on(cfg)
                        },
                    )
                    .await?;
                updates.restart_if_updated(registered)?;
                eprintln!("tapekeep watch: shutting down cleanly");
            }
            if let Some(serving) = otlp_task {
                serving.stop();
            }
        }

        Command::Up {
            port,
            db,
            tapekeepd,
            handle,
            workspace,
            interval_secs,
            once,
            no_open,
            leave_team: _,
        } => {
            let port = port.unwrap_or(DEFAULT_PORT);
            if json_mode {
                first_run::keep_stdout_for_json();
            }
            let has_person = !json_mode && io::stdin().is_terminal() && io::stdout().is_terminal();
            let db_path = db.unwrap_or_else(|| state_dir.join("local-archive.db"));
            if first_run::is_shown(has_person) && first_run::is_first(&state_dir, &db_path) {
                let cfg = load_config(&config_dir)?;
                let places = build_discovery_config(
                    &cfg.workspace_roots,
                    &workspace,
                    &cfg.harness_dirs,
                    cli_harness_dirs,
                );
                let ignore = load_global_traceignore(&config_dir)?;
                first_run::introduce(has_person, &logs_to_read(&places, &ignore));
            }
            let program = amp::ready().filter(|_| has_person);
            let is_new_question = load_config(&config_dir)?.amp_chats.is_none();
            if program.is_some() && is_new_question && first_run::is_shown(has_person) {
                println!();
            }
            let amp_answer = program
                .as_ref()
                .filter(|_| is_new_question)
                .and_then(|program| amp::ask_at_the_keyboard(program));
            fs::create_dir_all(&state_dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700));
            }
            let only_up = lock_the_start(&state_dir)?;
            self_update::forget_stopped_server(&state_dir);
            let daemon_bin = resolve_tapekeepd_bin(tapekeepd);
            let user_name = system_user_name();
            // why: after a question that got no answer, nobody sits there to answer another one
            let has_answered = program.is_none() || !is_new_question || amp_answer.is_some();
            let untold = UntoldSignIn::default();
            let sign_in = SignIn {
                user_name: &user_name,
                typed: handle.as_deref(),
                preset_password: None,
                may_ask: !json_mode && has_answered && open::is_person_there(),
                silent: false,
                untold: json_mode.then_some(&untold),
                generated: None,
            };
            let local_url = format!("http://127.0.0.1:{port}");
            let mut cfg = load_config(&config_dir)?;
            let db_path = std::path::absolute(&db_path)?;
            let mut local = cfg.clone();
            local.local_archive = Some(db_path.clone());
            let is_unnamed = cfg.is_unnamed_local_archive();
            if !is_unnamed {
                finish_old_queue_first(&state_dir, &server_id(&cfg), &server_id(&local))?;
            }
            let is_shown = first_run::is_shown(has_person);
            if !is_shown && !json_mode && !sign_in.may_ask && !db_path.exists() {
                eprintln!("{FIRST_IMPORT}");
            }
            let new_handle = create_local_archive(&daemon_bin, &db_path, &sign_in)?;
            let is_new = new_handle.is_some();
            if !is_shown && sign_in.may_ask && is_new {
                eprintln!("{FIRST_IMPORT}");
            }
            if is_new {
                first_run::first_import_begins(&state_dir);
            }
            let show = first_run::Show::begin(has_person, &state_dir, is_new);
            let token_handle = new_handle.as_deref().or(handle.as_deref());
            // why: another server's tokens mean nothing to the archive on this machine
            if is_new || (!is_unnamed && cfg.local_archive != local.local_archive) {
                local.token = None;
                local.read_token = None;
            }
            if is_new || cfg.local_archive != local.local_archive {
                local.namespace = "local".into();
            }
            if local.token.is_none() {
                let tok = mint_local_scoped_token(&daemon_bin, &db_path, token_handle, "ingest")?;
                local.token = Some(tok);
            }
            if local.read_token.is_none() {
                let read_tok =
                    mint_local_scoped_token(&daemon_bin, &db_path, token_handle, "export")?;
                local.read_token = Some(read_tok);
            }
            local.server_url = Some(local_url.clone());
            local.send_from = None;
            local.take_all_repos_without_a_list();
            if amp_answer.is_some() {
                local.amp_chats = amp_answer;
                local.amp_program = amp::installed();
            }
            // why: what records in the background works in another folder
            for root in &workspace {
                let root = std::path::absolute(root)?;
                if !local.workspace_roots.contains(&root) {
                    local.workspace_roots.push(root);
                }
            }
            merge_harness_dirs(&mut local.harness_dirs, cli_harness_dirs);
            keep_folders_from_the_shell(&mut local);
            let http = build_pinned_client()?;
            let saved_url = cfg.url_of_archive(&db_path).map(str::to_string);
            let places = Places {
                config_dir: &config_dir,
                db_path: &db_path,
                saved_url: saved_url.as_deref(),
                command: UP,
            };
            let program = std::env::current_exe()?;
            let programs = [program.as_path(), daemon_bin.as_path()];
            let services_fit =
                !once && background::services_fit(&config_dir, &state_dir, &db_path, programs);
            let mut use_service = services_fit || places.starts_elsewhere_at_login(port);
            let moved_from = places.move_to(&http, port).await?;
            if let Some(old) = moved_from {
                first_run::tell(&moved(old, port));
            }
            let outdated = places.stop_outdated(&http, port, &daemon_bin).await?;
            if outdated == Some(StartedBy::Service) && places.starts_at_login() {
                use_service = true;
            }
            if use_service
                && places.hand_over_to_service(&http).await == Some(StartedBy::Hand)
                && !once
            {
                first_run::tell(
                    "The background service runs tapekeepd from now on. Options you gave it yourself no longer apply.",
                );
            }
            let mut queue = Queue::open(&state_dir, Limits::default())?;
            if is_unnamed {
                queue.move_uploads(&server_id(&cfg), &server_id(&local))?;
            }
            let saved = save_changes(&config_dir, &cfg, &local, Server::Chosen)?;
            queue.resume()?;
            drop(queue);
            cfg = saved.config;

            let bg_service = use_service.then(|| {
                let server = ServiceInstallOptions {
                    dry_run: false,
                    enable: true,
                    with_watcher: false,
                    interval_secs,
                    with_local_daemon: true,
                    port,
                    db_path: Some(db_path.clone()),
                    tapekeepd_bin: Some(daemon_bin.clone()),
                };
                try_user_services(&server, &config_dir, &state_dir)
            });

            let mut is_up = places
                .running(&http)
                .await
                .is_some_and(|own| own.is_on(port));
            if !is_up && let Some(service) = bg_service.as_ref().filter(|s| s.enabled) {
                match service_starts(&http, &db_path, port, &service.unit_names[0]).await {
                    ServiceStart::Up => is_up = true,
                    ServiceStart::Ended => first_run::say(
                        "The background service ended before its server answered. Starting the server directly.",
                    ),
                    ServiceStart::Silent => bail!(
                        "the background service runs, but its server does not answer on {local_url} yet.\nRun this again in a few minutes. To see what the server says: `tapekeep down`, then `{UP}`."
                    ),
                }
            }

            let log_path = state_dir.join("tapekeepd.log");
            let mut spawned_pid: Option<u32> = None;
            if !is_up {
                let start = Start {
                    places: &places,
                    daemon_bin: &daemon_bin,
                    log_path: &log_path,
                    port,
                };
                spawned_pid = Some(start.run(&http).await?);
            }
            let was_outdated = outdated.is_some();
            if let Some(started_by) = outdated {
                first_run::tell(restarted(started_by));
            }
            drop(only_up);
            let page = format!("{local_url}/login");
            if !is_shown && is_new && sign_in.may_ask {
                let is_open = !no_open && open::show_in_browser(&page);
                let what = if is_open {
                    "Your browser opens"
                } else {
                    "Sign in at"
                };
                println!("{what} {page}\n");
            }

            let redactor = Arc::new(load_redactor(&config_dir, &state_dir)?);
            let global_ignore = load_global_traceignore(&config_dir)?;
            if let Some(show) = &show {
                show.import_begins((!no_open && sign_in.may_ask).then_some(page));
            }
            let collecting = Collecting {
                state_dir: &state_dir,
                redactor: &redactor,
                ignore: &global_ignore,
                http: &http,
                facts: show.as_ref().map(first_run::Show::facts),
            };
            let import_began = Utc::now();
            let mut collector = collecting.start(Limits::default()).await?;
            let mut amp_server = AmpServer::new(&state_dir, &config_dir, once);
            let import = match &mut collector {
                Some(collector) => {
                    let mut said = ImportProgress::new(&local_url);
                    let has_ended = Arc::clone(&amp_server.has_ended);
                    let untold = Arc::clone(&untold.0);
                    amp_server.stop_with(
                        format!("Import stopped, `tapekeep up` continues it later. The server keeps running at {local_url} (`tapekeep down` stops it)."),
                        move || tell_unfinished(&untold),
                    );
                    let import = collecting.run(&cfg, collector, &mut amp_server, |p| {
                        let ended = otlp_rx::locked(&has_ended);
                        if !*ended {
                            match &show {
                                Some(show) => show.progress(p),
                                None if json_mode => {}
                                None => said.show(p),
                            }
                        }
                    });
                    let import = import.await;
                    amp_server.stop_as_before();
                    import.map(Some)
                }
                None => Ok(None),
            };
            // why: what records in the background needs the lock this process still holds
            let was_free = collector.take().is_some();
            let mut watcher_service = None;
            let recorder = if once {
                Ok(Recorder::Nobody)
            } else if was_free {
                let server_is_service = bg_service.as_ref().is_some_and(|s| s.enabled);
                if services_fit && server_is_service {
                    let watcher = ServiceInstallOptions {
                        dry_run: false,
                        enable: true,
                        with_watcher: true,
                        interval_secs,
                        with_local_daemon: false,
                        port,
                        db_path: None,
                        tapekeepd_bin: None,
                    };
                    let mut service = try_user_services(&watcher, &config_dir, &state_dir);
                    if service.enabled
                        && !background::service_records(&state_dir, &service.unit_names[0]).await
                    {
                        service.enabled = false;
                        service.enable_note = Some("it ended right after its start".into());
                        let _ = remove_services(&service.written_paths);
                    }
                    watcher_service = Some(service);
                }
                if watcher_service.as_ref().is_some_and(|s| s.enabled) {
                    Ok(Recorder::Service)
                } else {
                    background::start_detached(&program, &config_dir, &state_dir, interval_secs)
                        .await
                        .map(|watcher| Recorder::Detached(watcher.pid))
                }
            } else {
                Ok(Recorder::now(&config_dir, &state_dir).await)
            };
            let records = *recorder.as_ref().unwrap_or(&Recorder::Nobody);
            let collected = import?;
            if collected.is_some() {
                first_run::import_is_done(&state_dir, import_began);
            }

            if let Some(show) = &show {
                let mut notes = Vec::new();
                if !cfg.capture_all_repos {
                    notes.push(format!("Repos: {}", describe_capture_policy(&cfg)));
                }
                let amp = load_amp_status(&state_dir);
                notes.extend(amp::describe(&cfg, amp.as_ref()).map(|line| format!("Amp: {line}")));
                notes.extend(claude_folders_hint(&claude_folders_not_read(
                    &cfg,
                    cli_harness_dirs,
                )));
                show.finish(first_run::Finished {
                    collected: collected.as_ref(),
                    queue: &QueueStatus::read(&state_dir, &server_id(&cfg))?,
                    notes,
                    http: &http,
                    url: &local_url,
                    read_token: cfg.read_token.as_deref(),
                    recorder: records,
                    is_once: once,
                })
                .await;
            } else if json_mode {
                let queue = QueueStatus::read(&state_dir, &server_id(&cfg))?;
                let is_enabled = |s: &ServiceInstallOutcome| s.enabled;
                let services: Vec<_> = bg_service.iter().chain(&watcher_service).collect();
                let answer = serde_json::json!({
                    "completed": recorder.is_ok(),
                    "url": local_url,
                    "console": format!("{local_url}/sessions"),
                    "database": db_path,
                    "server": {
                        "started_pid": spawned_pid,
                        "log": spawned_pid.map(|_| &log_path),
                        "is_service": bg_service.as_ref().is_some_and(is_enabled),
                        "was_outdated": was_outdated,
                        "moved_from": moved_from.map(|old| format!("http://{old}")),
                    },
                    "services": services,
                    "recording_in_background": records.is_in_background(),
                    "watcher_pid": records.pid(),
                    "watcher_log": records.pid().map(|_| state_dir.join(background::WATCHER_LOG)),
                    "stops_at_logout": records == Recorder::Service && background::stops_at_logout(),
                    "capture_all_repos": cfg.capture_all_repos,
                    "allowed_repos": cfg.allowed_repos,
                    "import": collected.as_ref().map(|c| serde_json::json!({
                        "events": c.events,
                        "logs": c.logs,
                        "still_being_written": c.waiting,
                        "errors": c.errors,
                        "closed_folders": c.closed,
                        "without_folder": c.without_folder,
                    })),
                    "queue": queue,
                    "amp": amp::describe(&cfg, load_amp_status(&state_dir).as_ref()),
                    "claude_folders_not_read": claude_folders_not_read(&cfg, cli_harness_dirs),
                    "sign_in": untold.take(),
                });
                println!("{}", serde_json::to_string_pretty(&answer)?);
            } else {
                println!("Tapekeep local archive is live:");
                println!("  Console  : {local_url}/sessions");
                println!("  Database : {}", db_path.display());
                if let Some(pid) = spawned_pid {
                    println!(
                        "  Daemon   : tapekeepd pid {pid} (log {})",
                        log_path.display()
                    );
                } else if bg_service.as_ref().is_some_and(|s| s.enabled) {
                    println!("  Daemon   : managed by user service on {local_url}");
                } else {
                    println!("  Daemon   : attached to existing tapekeepd on {local_url}");
                }
                for svc in bg_service.iter().chain(&watcher_service) {
                    if svc.enabled {
                        println!(
                            "  Services : enabled & running ({})",
                            svc.unit_names.join(", ")
                        );
                    } else {
                        println!(
                            "  Services : not used; note: {}",
                            svc.enable_note.as_deref().unwrap_or("they did not start")
                        );
                    }
                }
                match records {
                    Recorder::Nobody => {
                        if once {
                            println!(
                                "  Recording: off (--once; local archive server stays running until `tapekeep down`)"
                            );
                        }
                    }
                    Recorder::Service => {
                        println!("  Recording: in the background, by user service")
                    }
                    Recorder::Detached(pid) => println!(
                        "  Recording: in the background, pid {pid} (log {}); after a restart of this computer, run `{UP}` again",
                        state_dir.join(background::WATCHER_LOG).display()
                    ),
                    Recorder::Elsewhere => {
                        println!("  Recording: another Tapekeep is recording already");
                    }
                }
                println!("  Repos    : {}", describe_capture_policy(&cfg));
                print_import(
                    collected.as_ref(),
                    &QueueStatus::read(&state_dir, &server_id(&cfg))?,
                    &cfg,
                );
                print_amp("  Amp      : ", &cfg, &state_dir);
                println!(
                    "  Query    : tapekeep search <words> | tapekeep stats | tapekeep down (to stop)"
                );
                print_claude_folders(&claude_folders_not_read(&cfg, cli_harness_dirs));
            }

            recorder?;
            let is_new_service = watcher_service.is_some_and(|service| service.enabled);
            if is_new_service && !json_mode {
                background::tell_about_logout();
            }
        }

        Command::Service { action } => match action {
            ServiceAction::Install {
                dry_run,
                enable,
                with_local_daemon,
                port,
                db,
                tapekeepd,
            } => {
                if cfg!(windows) {
                    bail!(NO_WINDOWS_SERVICE);
                }
                if enable && !dry_run && service_manager::is_silent() {
                    return Err(service_manager::no_service(with_local_daemon).into());
                }
                let default_db = state_dir.join("local-archive.db");
                let db_path = std::path::absolute(db.as_ref().unwrap_or(&default_db))?;
                let only_up = if with_local_daemon && enable && !dry_run {
                    fs::create_dir_all(&state_dir)?;
                    Some(lock_the_start(&state_dir)?)
                } else {
                    None
                };
                let mut cfg = load_config(&config_dir)?;
                let is_saved = cfg.url_of_archive(&db_path).is_some();
                let places = Places {
                    config_dir: &config_dir,
                    db_path: &db_path,
                    saved_url: cfg.url_of_archive(&db_path),
                    command: INSTALL,
                };
                let http = build_pinned_client()?;
                let known_port = places.known_port(&http).await;
                let port = port.or(known_port).unwrap_or(DEFAULT_PORT);
                let mut moved_from = None;
                if with_local_daemon && !dry_run {
                    if let Some(old) = known_port.filter(|old| !enable && *old != port) {
                        return Err(needs_enable_to_move(old, port).into());
                    }
                    if enable {
                        places.refuse_stranger(&http, port).await?;
                    }
                    // why: a server started without an account can never be signed in to
                    let daemon_bin = resolve_tapekeepd_bin(tapekeepd.clone());
                    fs::create_dir_all(&state_dir)?;
                    let user_name = system_user_name();
                    let sign_in = SignIn {
                        user_name: &user_name,
                        typed: None,
                        preset_password: None,
                        may_ask: !json_mode && open::is_person_there(),
                        silent: false,
                        untold: None,
                        generated: None,
                    };
                    if create_local_archive(&daemon_bin, &db_path, &sign_in)?.is_some() {
                        println!("Run `{UP}` to collect your sessions into this archive.\n");
                    }
                    if enable {
                        moved_from = places.move_to(&http, port).await?;
                        places.hand_over_to_service(&http).await;
                        let url = format!("http://127.0.0.1:{port}");
                        if is_saved && cfg.server_url.as_deref() != Some(&url) {
                            let old = cfg.clone();
                            cfg.server_url = Some(url);
                            cfg.local_archive = Some(db_path.clone());
                            cfg.send_from = None;
                            if old.is_unnamed_local_archive() {
                                Queue::open(&state_dir, Limits::default())?
                                    .move_uploads(&server_id(&old), &server_id(&cfg))?;
                            }
                            cfg = save_changes(&config_dir, &old, &cfg, Server::Chosen)?.config;
                        }
                    }
                }
                if !dry_run {
                    let before = cfg.clone();
                    merge_harness_dirs(&mut cfg.harness_dirs, cli_harness_dirs);
                    keep_folders_from_the_shell(&mut cfg);
                    if cfg.harness_dirs != before.harness_dirs {
                        save_changes(&config_dir, &before, &cfg, Server::AsSaved)?;
                    }
                }
                let outcome = install_user_services(
                    &ServiceInstallOptions {
                        dry_run,
                        enable,
                        with_watcher: true,
                        interval_secs: EVERY_SECS,
                        with_local_daemon,
                        port,
                        db_path: Some(db_path.clone()),
                        tapekeepd_bin: tapekeepd,
                    },
                    &config_dir,
                    &state_dir,
                )?;
                if only_up.is_some() {
                    let is_up = outcome.enabled
                        && service_starts(&http, &db_path, port, &outcome.unit_names[0]).await
                            == ServiceStart::Up;
                    if let Some(old) = moved_from {
                        eprintln!("{}", moved(old, port));
                    }
                    if !is_up {
                        eprintln!(
                            "The server is not running yet on http://127.0.0.1:{port}. `tapekeep up` starts it, or says why it cannot."
                        );
                    }
                }
                drop(only_up);
                if dry_run {
                    for (name, body) in &outcome.rendered_units {
                        println!("# {name}\n{body}");
                    }
                } else if json_mode {
                    println!("{}", serde_json::to_string_pretty(&outcome)?);
                } else {
                    for p in &outcome.written_paths {
                        println!("Wrote user service file: {}", p.display());
                    }
                    if outcome.enabled {
                        println!("Enabled and started: {}", outcome.unit_names.join(", "));
                    } else if let Some(note) = outcome.enable_note {
                        println!("{note}");
                    }
                }
            }
            ServiceAction::Uninstall => {
                if !unreached_services(&config_dir).is_empty() {
                    eprintln!("{}", service_manager::GOES_ON);
                }
                let removed = uninstall_user_services(&config_dir)?;
                if json_mode {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({ "removed": removed }))?
                    );
                } else if removed.is_empty() {
                    println!("No installed Tapekeep user services found.");
                } else {
                    for p in &removed {
                        println!("Removed user service: {}", p.display());
                    }
                }
            }
            ServiceAction::Status => {
                let cfg = load_config(&config_dir)?;
                let queue = QueueStatus::read(&state_dir, &server_id(&cfg))?;
                let installed = installed_user_service_paths(&config_dir);
                let poll_errors = load_last_poll_errors(&state_dir);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "queue": queue,
                        "installed_services": installed,
                        "recording": background::is_recording(&state_dir),
                        "closed_folders": load_closed_folders(&state_dir),
                        "last_poll_errors": poll_errors,
                    }))?
                );
            }
        },

        Command::Ingest {
            format: _,
            flush,
            all_repos,
        } => {
            let mut cfg = load_config(&config_dir)?;
            if let Some(u) = cli.url {
                cfg.switch_server(&state_dir, &u, cli.token.is_some())?;
            }
            if let Some(t) = cli.token {
                cfg.token = Some(t);
            }
            let redactor = load_redactor(&config_dir, &state_dir)?;
            let queue = Arc::new(Mutex::new(Queue::open(&state_dir, Limits::default())?));
            let allowed =
                (!all_repos && !cfg.capture_all_repos).then_some(cfg.allowed_repos.as_slice());
            let target = json_import::ImportTarget {
                namespace: &cfg.namespace,
                client_id: &cfg.client_id,
                host_label: &cfg.host_label,
                server: &server_id(&cfg),
                origin: "standard input",
                redactor: &redactor,
                queue: &queue,
            };
            let discovery = capture_settings(&cfg).discovery;
            let lines = JsonLines::new(&cfg.namespace, allowed).unless_logged(Box::new(
                move |harness, id| tapekeep_harnesses::has_session_log(&discovery, harness, id),
            ));
            let report = json_import::import_lines(&target, lines, &mut io::stdin().lock())?;
            if !json_mode {
                report.print();
            }
            let mut sent_uploads = None;
            let mut flushed_by_watcher = false;
            if flush && let (Some(u), Some(t)) = (cfg.server_url.as_deref(), cfg.token.as_deref()) {
                let server = server_id(&cfg);
                if let Some(mut collector) = Collector::open(&state_dir, Limits::default())? {
                    let http = build_pinned_client()?;
                    address_waiting(&cfg, &state_dir, &mut collector)?;
                    let sent = upload_waiting(&http, u, t, &server, &mut collector).await?;
                    sent_uploads = Some(sent);
                    if !json_mode {
                        println!("Sent {sent} upload(s) to {u}.");
                    }
                } else {
                    let before_waiting = QueueStatus::read(&state_dir, &server)?.waiting_uploads;
                    if before_waiting == 0 {
                        flushed_by_watcher = true;
                    } else {
                        let flush_req = state_dir.join(collect::FLUSH_REQUEST);
                        let nonce = format!(
                            "{}-{}",
                            std::process::id(),
                            Utc::now().timestamp_nanos_opt().unwrap_or_default()
                        );
                        let _ = fs::write(&flush_req, &nonce);
                        let began = Instant::now();
                        while began.elapsed() < Duration::from_secs(15) {
                            if let Some(mut collector) =
                                Collector::open(&state_dir, Limits::default())?
                            {
                                let _ = fs::remove_file(&flush_req);
                                let http = build_pinned_client()?;
                                address_waiting(&cfg, &state_dir, &mut collector)?;
                                let sent =
                                    upload_waiting(&http, u, t, &server, &mut collector).await?;
                                sent_uploads = Some(sent);
                                if !json_mode {
                                    println!("Sent {sent} upload(s) to {u}.");
                                }
                                break;
                            }
                            let status = QueueStatus::read(&state_dir, &server)?;
                            if status.waiting_uploads == 0 {
                                flushed_by_watcher = true;
                                break;
                            }
                            if !flush_req.exists() && status.waiting_reason.is_some() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        if fs::read_to_string(&flush_req).ok().as_deref() == Some(nonce.as_str()) {
                            let _ = fs::remove_file(&flush_req);
                        }
                    }
                    if sent_uploads.is_none() && !json_mode {
                        if flushed_by_watcher {
                            println!("Flushed via the running Tapekeep watcher.");
                        } else {
                            println!("The running Tapekeep watcher uploads them.");
                        }
                    }
                }
                if !json_mode {
                    print_missing(
                        "Archive: ",
                        &QueueStatus::read(&state_dir, &server)?,
                        load_last_poll_errors(&state_dir).len(),
                        &load_closed_folders(&state_dir),
                    );
                }
            } else if flush && !json_mode {
                eprintln!("not uploaded yet: no server is set up (`tapekeep login`)");
            }
            if json_mode {
                let mut answer = report.to_json();
                answer["sent_uploads"] = serde_json::json!(sent_uploads);
                answer["flushed_by_watcher"] = serde_json::json!(flushed_by_watcher);
                answer["waiting_uploads"] = serde_json::json!(
                    QueueStatus::read(&state_dir, &server_id(&cfg))?.waiting_uploads
                );
                println!("{}", serde_json::to_string_pretty(&answer)?);
            }
            report.fail_if_incomplete()?;
        }

        Command::Status => {
            let cfg = load_config(&config_dir)?;
            let queue = QueueStatus::read(&state_dir, &server_id(&cfg))?;
            let poll_errors = load_last_poll_errors(&state_dir);
            let stops = load_allowlist_stops(&state_dir, &cfg);
            let left_out = load_left_out(&state_dir);
            let without_folder = load_without_folder(&state_dir);
            let closed = load_closed_folders(&state_dir);
            let archive = cfg.local_archive.as_deref().filter(|_| cli.url.is_none());
            let url = cli.url.or(cfg.server_url.clone());
            let server_ok = if let Some(ref u) = url {
                if let Ok(valid) = validate_server_url(u) {
                    let http = build_pinned_client()?;
                    match proven_url(&http, valid.as_str(), archive).await {
                        Ok(server) => http
                            .get(format!("{server}/healthz"))
                            .send()
                            .await
                            .is_ok_and(|r| r.status().is_success()),
                        Err(_) => false,
                    }
                } else {
                    false
                }
            } else {
                false
            };
            let not_read = claude_folders_not_read(&cfg, cli_harness_dirs);
            let older = match OldArchive::left_for_a_team(&cfg) {
                Some(old) => old.look(&build_pinned_client()?).await,
                None => None,
            };
            let older_chats = OlderChats::of(&state_dir, &cfg);
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "server_url": url,
                        "server_reachable": server_ok,
                        "recording": background::is_recording(&state_dir),
                        "capture_all_repos": cfg.capture_all_repos,
                        "allowed_repos": cfg.allowed_repos,
                        "harness_dirs": cfg.harness_dirs,
                        "queue": queue,
                        "stopped_by_allowlist": stops,
                        "left_out_by_traceignore": left_out,
                        "left_out_without_folder": without_folder,
                        "closed_folders": closed,
                        "amp": {"amp_chats": cfg.amp_chats, "last": load_amp_status(&state_dir)},
                        "last_poll_errors": poll_errors,
                        "claude_folders_not_read": not_read,
                        "older_sessions": older,
                        "send_from": cfg.send_from,
                        "chats_not_sent": older_chats.count(),
                    }))?
                );
            } else if url.is_none()
                && !cfg.capture_all_repos
                && cfg.allowed_repos.is_empty()
                && cfg.harness_dirs.is_empty()
                && cfg.amp_chats.is_none()
                && older.is_none()
                && load_amp_status(&state_dir).is_none()
                && queue.logs_read == 0
                && queue.waiting_uploads == 0
                && left_out.is_empty()
                && without_folder.no_folder == 0
                && without_folder.new_folder_not_named == 0
                && closed.is_empty()
                && older_chats.count() == 0
                && stops.is_empty()
                && poll_errors.is_empty()
                && background::is_recording(&state_dir) != Some(true)
            {
                println!("Tapekeep is not set up yet.");
                println!("  Run `tapekeep setup` to configure your archive and start recording.");
                print_amp("Amp              : ", &cfg, &state_dir);
                print_claude_folders(&not_read);
            } else {
                println!(
                    "Server URL       : {}",
                    url.as_deref().unwrap_or("(not configured)")
                );
                println!(
                    "Server Reachable : {}",
                    if server_ok { "yes" } else { "no" }
                );
                println!(
                    "Recording        : {}",
                    background::describe(&cfg, &state_dir)
                );
                println!("Capture Policy   : {}", describe_capture_policy(&cfg));
                if !cfg.harness_dirs.is_empty() {
                    let total_dirs: usize = cfg.harness_dirs.values().map(Vec::len).sum();
                    println!("Custom Profiles  : {total_dirs} configured dir(s)");
                }
                print_missing("Archive          : ", &queue, poll_errors.len(), &closed);
                if let Some(older) = &older {
                    println!(
                        "Older Sessions   : on this computer. To look at them, {}",
                        older.how_to_look()
                    );
                }
                if let Some(line) = older_chats.describe() {
                    println!("Not Sent         : {line}");
                }
                for line in describe_stops(&stops, &cfg.allowed_repos) {
                    println!("                   {line}");
                }
                for (n, LeftOut { file, chats }) in left_out.iter().take(5).enumerate() {
                    let label = ["Left Out         : ", "                   "][n.min(1)];
                    let chats = match chats {
                        1 => "1 chat".to_string(),
                        n => format!("{n} chats"),
                    };
                    println!("{label}{chats} by {}", printable(file));
                }
                if left_out.len() > 5 {
                    println!(
                        "                   and more by {} other files: `tapekeep status --json` lists all",
                        left_out.len() - 5
                    );
                }
                for line in without_folder.describe() {
                    println!("Left Out         : {line}");
                }
                print_amp("Amp              : ", &cfg, &state_dir);
                println!("Logs Read        : {}", queue.logs_read);
                let late = logs_after_telemetry(&cfg, &queue.imported_sessions);
                if !late.is_empty() {
                    println!(
                        "Logs Not Read    : {} (these sessions came as telemetry first, so the rest of them is taken from telemetry only)",
                        late.len()
                    );
                    for id in &late {
                        println!("  - {}", printable(id));
                    }
                }
                println!(
                    "Queue On Disk    : {}",
                    format_human_bytes(queue.used_bytes)
                );
                println!("Last Poll Errors : {}", poll_errors.len());
                for pe in poll_errors.iter().take(5) {
                    let line = format!("  - [{}] {}: {}", pe.harness, pe.path, pe.error);
                    println!("{}", for_reader(&line));
                }
                if poll_errors.len() > 5 {
                    println!(
                        "  - and {} more: `tapekeep status --json` lists all",
                        poll_errors.len() - 5
                    );
                }
                print_claude_folders(&not_read);
            }
        }

        Command::Login {
            read_token,
            force,
            repos,
        } => {
            let before = load_config(&config_dir)?;
            let mut cfg = before.clone();
            let url = cli.url.or_else(|| cfg.server_url.clone()).ok_or_else(|| {
                anyhow::anyhow!("server URL not set: pass --url <https://host:7620>")
            })?;
            let clean_tok = cli
                .token
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            let clean_read = read_token
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            if clean_tok.is_none() && clean_read.is_none() {
                bail!("pass --token <tk_ing_...> and/or --read-token <tk_rd_...>");
            }
            let has_dropped = cfg.switch_server(&state_dir, &url, true)?;
            let given: Vec<&str> = [&clean_tok, &clean_read]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect();
            let not_checked = match force {
                true => Some("the token was not checked, because of --force".to_string()),
                false => why_not_checked(&cfg, &given).await?,
            };
            let mut updated_ingest = false;
            let mut updated_read = false;
            if let Some(tok) = clean_tok {
                if tok.starts_with("tk_rd_")
                    || tok.starts_with("tk_mcp_")
                    || tok.starts_with("tk_exp_")
                {
                    // why: read/export/MCP tokens must not overwrite a working ingest token
                    cfg.read_token = Some(tok);
                    updated_read = true;
                } else if tok.starts_with("tk_adm_") {
                    if cfg.token.is_none() {
                        cfg.token = Some(tok.clone());
                        updated_ingest = true;
                    }
                    cfg.read_token = Some(tok);
                    updated_read = true;
                } else {
                    cfg.token = Some(tok);
                    updated_ingest = true;
                }
            }
            if let Some(rt) = clean_read {
                cfg.read_token = Some(rt);
                updated_read = true;
            }
            let is_told = repos.are_named();
            if is_told {
                repos.save_in(&mut cfg);
            }
            let sending = Sending::new(&before, &cfg, is_told);
            let has_person = !json_mode && io::stdin().is_terminal() && io::stdout().is_terminal();
            sending.needs_a_person(has_person)?;
            let ignore = load_global_traceignore(&config_dir)?;
            let Some(old_chats) = sending.ask(&cfg, &ignore, &state_dir)? else {
                return Ok(());
            };
            if has_dropped && !json_mode {
                println!(
                    "Removed the tokens saved for {}.",
                    before.server_url.as_deref().unwrap_or("an unknown server")
                );
            }
            let saved = save_changes(&config_dir, &before, &cfg, Server::Chosen)?.path;
            let resumed = if updated_ingest {
                Queue::open(&state_dir, Limits::default())?.resume()?
            } else {
                0
            };
            let sends_no_repo =
                updated_ingest && !cfg.capture_all_repos && cfg.allowed_repos.is_empty();
            if json_mode {
                let answer = serde_json::json!({
                    "config": saved,
                    "server_url": cfg.server_url,
                    "saved_ingest_token": updated_ingest,
                    "saved_read_token": updated_read,
                    "token_checked": not_checked.is_none(),
                    "token_not_checked_because": not_checked,
                    "removed_tokens_for": before.server_url.filter(|_| has_dropped),
                    "resumed_uploads": resumed,
                    "sends_no_repo": sends_no_repo,
                });
                println!("{}", serde_json::to_string_pretty(&answer)?);
                return Ok(());
            }
            if let Some(why) = not_checked {
                eprintln!("note: {}", for_reader(&why));
            }
            let kinds = match (updated_ingest, updated_read) {
                (true, true) => "ingest + read credentials",
                (true, false) => "ingest credentials",
                (false, true) => "read/query credentials",
                (false, false) => "credentials",
            };
            println!(
                "Saved {kinds} to {} (mode 0600); {resumed} held upload(s) will be tried again.",
                saved.display()
            );
            if sends_no_repo {
                println!("{NO_REPO_CHOSEN}");
            }
            if let Some(line) = old_chats.line {
                println!("{line}");
            }
        }
    }

    Ok(())
}

async fn token_owner(
    http: &Client,
    base_url: &str,
    token: &str,
) -> std::result::Result<serde_json::Value, CliError> {
    let resp = http
        .get(format!("{base_url}/v1/me"))
        .bearer_auth(token)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .send()
        .await
        .map_err(|e| {
            CliError::new(
                E_SERVER_UNREACHABLE,
                format!("could not authenticate with {base_url}/v1/me: {e}"),
                "Confirm tapekeepd is reachable over HTTPS (or loopback HTTP).",
            )
        })?;
    if resp.status().as_u16() == 401 {
        return Err(token_refused("pass it with `--token <new-token>`"));
    }
    Ok(check_http_response(resp)
        .await?
        .json()
        .await
        .unwrap_or_default())
}

// why: a server that cannot be reached right now must not stop anybody from saving a token for later
async fn why_not_checked(
    cfg: &ClientConfig,
    tokens: &[&str],
) -> std::result::Result<Option<String>, CliError> {
    let http = build_pinned_client().map_err(map_anyhow_error)?;
    let archive = cfg.local_archive.as_deref();
    let url = cfg.server_url.as_deref().unwrap_or_default();
    let server = match proven_url(&http, url, archive).await {
        Ok(server) => server,
        Err(not_ours) => {
            return Ok(Some(format!(
                "the token was not checked: {}",
                not_ours.what
            )));
        }
    };
    for token in tokens {
        match token_owner(&http, &server, token).await {
            Ok(_) => {}
            Err(e) if e.code == E_AUTH_REQUIRED => {
                return Err(CliError::new(
                    e.code,
                    format!("{}. Nothing was changed", e.message),
                    "Copy the token again, or get a new one from your admin. To save it anyway, add `--force`.",
                ));
            }
            Err(e) => return Ok(Some(format!("the token was not checked: {}", e.message))),
        }
    }
    Ok(None)
}

fn finish_old_queue_first(state_dir: &Path, from: &str, to: &str) -> Result<()> {
    if !from.is_empty() && from != to && QueueStatus::read(state_dir, from)?.old_format {
        bail!(
            "uploads from an earlier Tapekeep version are still waiting for {from}; run `tapekeep watch --once` first, then this command again"
        );
    }
    Ok(())
}

fn print_missing(label: &str, queue: &QueueStatus, unread_files: usize, closed: &[ClosedFolder]) {
    let pad = " ".repeat(label.len());
    for (i, line) in
        missing_from_archive(queue, unread_files, closed, Utc::now().timestamp_millis())
            .iter()
            .enumerate()
    {
        println!("{}{}", if i == 0 { label } else { &pad }, for_reader(line));
    }
}

fn print_amp(label: &str, cfg: &ClientConfig, state_dir: &Path) {
    if let Some(line) = amp::describe(cfg, load_amp_status(state_dir).as_ref()) {
        println!("{label}{line}");
    }
}

struct ImportProgress<'a> {
    url: Option<&'a str>,
    began: Instant,
    next: Duration,
}

impl<'a> ImportProgress<'a> {
    fn new(url: &'a str) -> Self {
        Self {
            url: Some(url),
            began: Instant::now(),
            next: Duration::ZERO,
        }
    }

    fn show(&mut self, p: Progress) {
        if let Some(url) = self.url.take() {
            eprintln!(
                "You can open {url}/sessions now. Your newest sessions come first, and the rest follows."
            );
        }
        let now = self.began.elapsed();
        if p.done == 0 || now < self.next {
            return;
        }
        eprintln!("Imported {} of {} session logs.", p.done, p.logs);
        self.next = now + (now / 5).clamp(Duration::from_secs(5), Duration::from_secs(60));
    }
}

fn print_import(collected: Option<&Collected>, queue: &QueueStatus, cfg: &ClientConfig) {
    match collected {
        Some(c) => println!(
            "  Backfill : {} redacted event(s) read from {} log(s)",
            c.events, c.logs
        ),
        None => println!("  Backfill : another Tapekeep is already collecting"),
    }
    let unread_files = collected.map_or(0, |c| c.errors.len());
    let closed = collected.map_or(&[][..], |c| &c.closed);
    let is_all_there = unread_files == 0 && closed.is_empty() && queue.all_archived();
    let has_no_repo = !cfg.capture_all_repos && cfg.allowed_repos.is_empty();
    // why: "everything is in the archive" would sound as if the team had the older sessions too
    if is_all_there && has_no_repo {
        println!("  Archive  : nothing goes there until you name a repo with `--allow-repo`");
    } else if is_all_there && cfg.send_from.is_some() {
        let from = if cfg.capture_all_repos {
            ""
        } else {
            " from the repos above"
        };
        println!("  Archive  : new messages{from} go to your team");
    } else {
        print_missing("  Archive  : ", queue, unread_files, closed);
    }
    for line in collected.map_or_else(Vec::new, |c| c.without_folder.describe()) {
        println!("  Left out : {line}");
    }
    if let Some(line) = collected.and_then(|c| still_being_written(c.waiting)) {
        println!("  Waiting  : {line}");
    }
}

fn describe_capture_policy(cfg: &ClientConfig) -> String {
    if cfg.capture_all_repos {
        "all repos (honoring .traceignore)".to_string()
    } else if !cfg.allowed_repos.is_empty() {
        format!("opt-in allowlist ({})", cfg.allowed_repos.join(", "))
    } else if cfg.server_url.is_none() {
        format!("not configured yet (run `{UP}` or `tapekeep connect`)")
    } else {
        "WARNING: opt-in allowlist is empty (0 traces will upload)".to_string()
    }
}

async fn resolve_remote_for_read(
    http: &Client,
    config_dir: &Path,
    cli_url: Option<String>,
    cli_token: Option<String>,
) -> std::result::Result<(String, String), CliError> {
    let explicit = cli_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let (url, cfg) = resolve_remote_config(http, config_dir, cli_url, explicit.is_some()).await?;
    Ok((url, read_token(&cfg, explicit)?.to_owned()))
}

async fn resolve_remote_config(
    http: &Client,
    config_dir: &Path,
    cli_url: Option<String>,
    has_new_token: bool,
) -> std::result::Result<(String, ClientConfig), CliError> {
    let mut cfg = load_config(config_dir).map_err(map_anyhow_error)?;
    if let Some(u) = cli_url {
        cfg.move_to(&u, has_new_token)?;
    }
    let url_raw = cfg.server_url.as_deref().ok_or_else(|| {
        CliError::new(
            E_USAGE,
            "server URL not set: pass --url or run `tapekeep up` / `tapekeep connect`",
            format!(
                "Run `{UP}` for a local archive, or `tapekeep login --url <url> --read-token <tk_rd_...>`."
            ),
        )
    })?;
    let valid = validate_server_url(url_raw).map_err(map_anyhow_error)?;
    let url = proven_url(http, valid.as_str(), cfg.local_archive.as_deref()).await?;
    Ok((url, cfg))
}

fn read_token<'a>(
    cfg: &'a ClientConfig,
    explicit: Option<&'a str>,
) -> std::result::Result<&'a str, CliError> {
    let tok = if let Some(t) = explicit {
        t
    } else if let Some(rt) = cfg.read_token.as_deref().filter(|t| !t.trim().is_empty()) {
        rt
    } else if let Some(t) = cfg.token.as_deref().filter(|t| !t.trim().is_empty()) {
        if t.starts_with("tk_ing_") {
            return Err(CliError::new(
                E_FORBIDDEN,
                "saved token is ingest-only (tk_ing_...) and cannot query or export sessions",
                "Mint a read/export token in the console and save it via `tapekeep login --read-token <tk_rd_...>`, or pass `--token <tk_rd_...>`.",
            ));
        }
        t
    } else {
        return Err(CliError::new(
            E_AUTH_REQUIRED,
            "read token not set: pass --token <tk_rd_...> or run `tapekeep login --read-token <tk_rd_...>`",
            "For a local solo vault, re-run `tapekeep up --once` to mint a local read token automatically.",
        ));
    };
    Ok(tok)
}

impl From<NotOurs> for CliError {
    fn from(not_ours: NotOurs) -> Self {
        Self::new(E_SERVER_UNREACHABLE, not_ours.what, not_ours.hint)
    }
}

fn format_compact_count(n: i64) -> String {
    let abs = n.unsigned_abs();
    if abs >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if abs >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn search_text(words: &[String], query: Option<String>) -> Option<String> {
    query.or_else(|| (!words.is_empty()).then(|| words.join(" ")))
}

fn canonical_harness(raw: &str) -> std::result::Result<String, CliError> {
    parse_harness_kind_alias(raw)
        .map(|kind| kind.as_str().to_string())
        .ok_or_else(|| CliError::new(E_USAGE, format!("unknown harness '{raw}'"), HARNESS_HINT))
}

fn other_server_error(port: u16, free: u16, health: &serde_json::Value, command: &str) -> CliError {
    let field = |name: &str| health.get(name).and_then(serde_json::Value::as_str);
    if field("backend").is_some_and(|b| b.ends_with("-demo")) {
        return CliError::new(
            E_INVALID_INPUT,
            format!("a Tapekeep demo is using port {port}, and its data is deleted when it closes"),
            format!(
                "Close the demo with Ctrl+C in its window, then run `{command}` again. To keep both, run `{command} --port {free}`."
            ),
        );
    }
    let what = if field("service") == Some("tapekeepd") {
        "a server that does not have this archive open"
    } else {
        "another program"
    };
    CliError::new(
        E_INVALID_INPUT,
        format!("{what} is already using port {port}"),
        format!("Stop that program, or run `{command} --port {free}`."),
    )
}

fn usage_error(err: &clap::Error) -> CliError {
    let text = err.to_string();
    let message = text
        .lines()
        .take_while(|l| !l.trim().is_empty())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    CliError::new(
        E_USAGE,
        message.trim_start_matches("error: "),
        "Run `tapekeep --help`, or `tapekeep <command> --help`, for the accepted options.",
    )
}

fn export_file_error(out: &Path, err: &io::Error) -> CliError {
    CliError::new(
        E_INVALID_INPUT,
        format!("could not write {}: {err}", out.display()),
        "Pass --out with a file in a folder you can write to.",
    )
}

fn trunc_cell(s: &str, max: usize) -> String {
    let clean = clean(s);
    let mut out: String = clean.chars().take(max).collect();
    if clean.chars().count() > max && max > 1 {
        out.pop();
        out.push('…');
    }
    out
}

fn resolve_demo_port(requested: Option<u16>) -> (u16, bool) {
    resolve_demo_port_for(requested, DEFAULT_PORT)
}

fn resolve_demo_port_for(requested: Option<u16>, default_port: u16) -> (u16, bool) {
    resolve_demo_port_with(requested, default_port, |port| {
        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
    })
}

fn resolve_demo_port_with(
    requested: Option<u16>,
    default_port: u16,
    can_bind: impl FnOnce(u16) -> bool,
) -> (u16, bool) {
    if let Some(port) = requested {
        return (port, false);
    }
    if can_bind(default_port) {
        (default_port, false)
    } else {
        (0, true)
    }
}

async fn repo_filter_has_zero_sessions(
    http: &Client,
    url: &str,
    tok: &str,
    repo: &str,
    harness: Option<&str>,
    has_error: bool,
) -> bool {
    let Ok(mut req_url) = Url::parse(&format!("{url}/v1/sessions")) else {
        return false;
    };
    {
        let mut qp = req_url.query_pairs_mut();
        qp.append_pair("limit", "1");
        qp.append_pair("repo", repo);
        if let Some(h) = harness {
            qp.append_pair("harness", h);
        }
        if has_error {
            qp.append_pair("has_error", "true");
        }
    }
    let Ok(resp) = http
        .get(req_url)
        .bearer_auth(tok)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .send()
        .await
    else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    resp.json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|body| body.as_array().map(Vec::is_empty))
        .unwrap_or(false)
}

async fn suggest_matching_repos(
    http: &Client,
    url: &str,
    tok: &str,
    requested_repo: &str,
) -> Vec<String> {
    let Ok(mut req_url) = Url::parse(&format!("{url}/v1/sessions")) else {
        return Vec::new();
    };
    req_url.query_pairs_mut().append_pair("limit", "500");
    let Ok(resp) = http
        .get(req_url)
        .bearer_auth(tok)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .send()
        .await
    else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(body) = resp.json::<serde_json::Value>().await else {
        return Vec::new();
    };
    let Some(rows) = body.as_array() else {
        return Vec::new();
    };
    let stored: BTreeSet<String> = rows
        .iter()
        .filter_map(|row| row.get("repo_slug").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|repo| !repo.is_empty())
        .map(str::to_string)
        .collect();
    matching_repo_suggestions(requested_repo, &stored)
}

fn matching_repo_suggestions(requested: &str, stored_repos: &BTreeSet<String>) -> Vec<String> {
    let trimmed = requested.trim().trim_matches('/');
    if trimmed.is_empty() || stored_repos.contains(requested) {
        return Vec::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let suffix = format!("/{lower}");
    stored_repos
        .iter()
        .filter(|repo| {
            let repo_lower = repo.to_ascii_lowercase();
            repo_lower == lower || repo_lower.ends_with(&suffix)
        })
        .take(5)
        .cloned()
        .collect()
}

fn format_repo_hint(requested: &str, suggestions: &[String]) -> String {
    let requested = clean(requested);
    let shown: Vec<String> = suggestions.iter().map(|s| clean(s)).collect();
    match shown.as_slice() {
        [] => String::new(),
        [only] => {
            format!("Note: 0 sessions matched --repo {requested}. Did you mean --repo {only}?")
        }
        many => format!(
            "Note: 0 sessions matched --repo {requested}. Similar repos in archive: {}",
            many.join(", ")
        ),
    }
}

fn format_search_table(body: &serde_json::Value) -> String {
    format_search_table_with_more(body, false)
}

fn format_search_table_with_more(body: &serde_json::Value, has_more: bool) -> String {
    let Some(rows) = body.as_array() else {
        return format!(
            "{}\n",
            serde_json::to_string_pretty(body).unwrap_or_default()
        );
    };
    if rows.is_empty() {
        return "No matching archived sessions found.\n".into();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "{:<36} {:<12} {:<10} {:<18} {:>5} {:>4} {:>7}  {}\n",
        "SESSION UID", "HARNESS", "DEV", "REPO", "EV", "ERR", "TOKENS", "TITLE"
    ));
    out.push_str(&format!("{}\n", "-".repeat(120)));
    for s in rows {
        let [uid, harness, dev, repo, ev, err, tokens, title] = session_cells(s);
        let (repo, title) = (trunc_cell(&repo, 18), trunc_cell(&title, 34));
        out.push_str(&format!(
            "{uid:<36} {harness:<12} {dev:<10} {repo:<18} {ev:>5} {err:>4} {tokens:>7}  {title}\n"
        ));
    }
    out.push_str(&how_to_inspect(rows, has_more));
    out
}

fn how_to_inspect(rows: &[serde_json::Value], has_more: bool) -> String {
    match rows[0].get("session_uid").and_then(|v| v.as_str()) {
        Some(first_uid) if has_more && rows.len() >= MAX_SEARCH_LIST_LIMIT as usize => format!(
            "\n{} session(s) shown (max; narrow with --repo, --harness, or a query).\nInspect one: tapekeep show {first_uid}\n",
            rows.len()
        ),
        Some(first_uid) if has_more => format!(
            "\n{} session(s) shown (more match; pass --limit <N> to see more).\nInspect one: tapekeep show {first_uid}\n",
            rows.len()
        ),
        Some(first_uid) => format!(
            "\n{} session(s). Inspect one: tapekeep show {first_uid}\n",
            rows.len()
        ),
        None => String::new(),
    }
}

fn session_cells(s: &serde_json::Value) -> [String; 8] {
    let uid = s.get("session_uid").and_then(|v| v.as_str()).unwrap_or("-");
    let harness = s.get("harness").and_then(|v| v.as_str()).unwrap_or("-");
    let actor = s
        .get("actor_handle")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    let repo = s.get("repo_slug").and_then(|v| v.as_str()).unwrap_or("-");
    let ev = s.get("event_count").and_then(|v| v.as_i64()).unwrap_or(0);
    let err = s.get("error_count").and_then(|v| v.as_i64()).unwrap_or(0);
    let tok = s.get("input_tokens").and_then(|v| v.as_i64()).unwrap_or(0)
        + s.get("output_tokens").and_then(|v| v.as_i64()).unwrap_or(0)
        + s.get("cache_read_tokens")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
    let title = match link_label(s) {
        Some(label) => format!("[{label}] {}", title_of(s)),
        None => title_of(s).to_string(),
    };
    [
        clean(uid),
        trunc_cell(harness, 12),
        trunc_cell(&format!("@{actor}"), 10),
        clean(repo),
        ev.to_string(),
        err.to_string(),
        format_compact_count(tok),
        clean(&title),
    ]
}

const SHOW_EVENTS_PER_REQUEST: usize = 2500;

const SHOW_RELATIVES: usize = 20;

fn link_label(ses: &serde_json::Value) -> Option<&'static str> {
    match ses["parent_link"].as_str()? {
        "sub_agent" => Some("sub-agent"),
        "fork" => Some("fork"),
        _ => None,
    }
}

fn title_of(ses: &serde_json::Value) -> &str {
    ses["title"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or("(untitled)")
}

fn format_family(body: &serde_json::Value, show_all: bool) -> String {
    let (ses, family) = (&body["session"], &body["family"]);
    let uid_of = |s: &serde_json::Value| s["session_uid"].as_str().map(str::to_string);
    let list = |name: &str| family[name].as_array().map_or(&[][..], Vec::as_slice);
    let mut out = String::new();
    if let Some(label) = link_label(ses) {
        let parents = list("parents");
        let chat = match (parents.last(), ses["parent_session_uid"].as_str()) {
            (Some(p), _) => format!(
                "{} ({})",
                uid_of(p).unwrap_or_default(),
                trunc_cell(title_of(p), 60)
            ),
            (None, Some(uid)) => uid.to_string(),
            (None, None) => "a chat that is not here, or that you may not open".into(),
        };
        out.push_str(&format!("Part of : {label} of {chat}\n"));
        if let [top, _, ..] = parents {
            out.push_str(&format!(
                "Top chat: {} ({})\n",
                uid_of(top).unwrap_or_default(),
                trunc_cell(title_of(top), 60),
            ));
        }
    }
    for (name, key) in [("Agents", "sub_agents"), ("Forks", "forks")] {
        let rows = list(key);
        if rows.is_empty() {
            continue;
        }
        out.push_str(&format!("{name:<8}: {}\n", rows.len()));
        let shown = if show_all { rows.len() } else { SHOW_RELATIVES };
        for r in rows.iter().rev().take(shown) {
            out.push_str(&format!(
                "  {:<36} {:>5} entries  {}\n",
                uid_of(r).unwrap_or_default(),
                r["event_count"].as_i64().unwrap_or(0),
                trunc_cell(title_of(r), 60),
            ));
        }
        if rows.len() > shown {
            out.push_str(&format!(
                "  and {} more. To see them: tapekeep show {} --all\n",
                rows.len() - shown,
                uid_of(ses).unwrap_or_default(),
            ));
        }
    }
    out
}

fn append_session_page(body: &mut serde_json::Value, mut page: serde_json::Value) -> usize {
    let got = page["events"].as_array().map_or(0, Vec::len);
    if let (Some(all), Some(more)) = (
        body.get_mut("events").and_then(|v| v.as_array_mut()),
        page.get_mut("events").and_then(|v| v.as_array_mut()),
    ) {
        all.append(more);
    } else {
        *body = page;
    }
    got
}

fn is_empty_record(ev: &serde_json::Value) -> bool {
    let text = |key: &str| ev.get(key).and_then(|v| v.as_str()).unwrap_or("").trim();
    matches!(text("event_kind"), "" | "meta")
        && text("text_body").is_empty()
        && text("tool_name").is_empty()
        && text("error_summary").is_empty()
}

fn format_session_detail(body: &serde_json::Value, show_raw: bool, show_all: bool) -> String {
    let Some(ses) = body.get("session") else {
        return format!(
            "{}\n",
            serde_json::to_string_pretty(body).unwrap_or_default()
        );
    };
    let mut out = String::new();
    let uid = ses
        .get("session_uid")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    let title = ses
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or("(untitled)");
    let harness = ses.get("harness").and_then(|v| v.as_str()).unwrap_or("-");
    let actor = ses
        .get("actor_handle")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    let repo = ses.get("repo_slug").and_then(|v| v.as_str()).unwrap_or("-");
    let branch = ses
        .get("git_branch")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    let model = ses
        .get("primary_model")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    // why: a line break in one of these could pass for a line of Tapekeep's own
    let [uid, title, harness, actor, repo, branch, model] =
        [uid, title, harness, actor, repo, branch, model].map(clean);
    let in_tok = ses
        .get("input_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let out_tok = ses
        .get("output_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cache_tok = ses
        .get("cache_read_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let err_cnt = ses.get("error_count").and_then(|v| v.as_i64()).unwrap_or(0);

    out.push_str(&format!("Session : {uid}\n"));
    out.push_str(&format!("Title   : {title}\n"));
    out.push_str(&format!(
        "Meta    : {harness} | @{actor} | {repo} ({branch}) | model {model}\n"
    ));
    out.push_str(&format!(
        "Tokens  : {} in | {} out | {} cache-read | {} error(s)\n",
        format_compact_count(in_tok),
        format_compact_count(out_tok),
        format_compact_count(cache_tok),
        err_cnt
    ));
    out.push_str(&format_family(body, show_all));
    if let Some(files) = body.get("files_touched").and_then(|v| v.as_array())
        && !files.is_empty()
    {
        let preview: Vec<String> = files
            .iter()
            .take(8)
            .filter_map(|pair| {
                let arr = pair.as_array()?;
                let path = arr.first()?.as_str()?;
                let op = arr.get(1)?.as_str().unwrap_or("touch");
                Some(clean(&format!("{op}:{path}")))
            })
            .collect();
        let more = files.len().saturating_sub(8);
        let tail = if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        };
        out.push_str(&format!("Files   : {}{tail}\n", preview.join(", ")));
    }
    out.push_str(&format!("{}\n", "-".repeat(88)));
    if let Some(events) = body.get("events").and_then(|v| v.as_array()) {
        let mut hidden = 0usize;
        for ev in events {
            if !show_raw && !show_all && is_empty_record(ev) {
                hidden += 1;
                continue;
            }
            let seq = ev.get("seq_num").and_then(|v| v.as_i64()).unwrap_or(0);
            let kind = ev
                .get("event_kind")
                .and_then(|v| v.as_str())
                .unwrap_or("meta");
            let tool = ev.get("tool_name").and_then(|v| v.as_str());
            let err = ev.get("error_summary").and_then(|v| v.as_str());
            let body_txt = ev.get("text_body").and_then(|v| v.as_str()).unwrap_or("");
            let label = clean(&match tool {
                Some(t) => format!("{kind}:{t}"),
                None => kind.to_string(),
            });
            let snippet = trunc_cell(err.unwrap_or(body_txt), 120);
            out.push_str(&format!("#{seq:03} [{label:<20}] {snippet}\n"));
            if show_raw && let Some(raw_json) = ev.get("raw_verbatim_json").and_then(|v| v.as_str())
            {
                out.push_str(&format!("     raw: {raw_json}\n"));
            }
        }
        if hidden > 0 {
            let records = if hidden == 1 { "record" } else { "records" };
            out.push_str(&format!(
                "\n{hidden} empty {records} hidden. To see them: tapekeep show {uid} --all\n"
            ));
        }
    }
    out
}

fn format_failures_table(body: &serde_json::Value) -> String {
    let Some(rows) = body.as_array() else {
        return format!(
            "{}\n",
            serde_json::to_string_pretty(body).unwrap_or_default()
        );
    };
    if rows.is_empty() {
        return "No tool failures recorded in the archive.\n".into();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "{:>5}  {:<14} {:<18} {:<16} {}\n",
        "COUNT", "HARNESS", "TOOL", "FINGERPRINT", "SAMPLE ERROR"
    ));
    out.push_str(&format!("{}\n", "-".repeat(100)));
    for f in rows {
        let [count, harness, tool, fingerprint, sample] = failure_cells(f);
        out.push_str(&format!(
            "{count:>5}  {:<14} {:<18} {:<16} {}\n",
            trunc_cell(&harness, 14),
            trunc_cell(&tool, 18),
            trunc_cell(&fingerprint, 16),
            trunc_cell(&sample, 48),
        ));
    }
    out
}

fn failure_cells(f: &serde_json::Value) -> [String; 5] {
    let count = f.get("occurrences").and_then(|v| v.as_i64()).unwrap_or(0);
    let harness = f.get("harness").and_then(|v| v.as_str()).unwrap_or("-");
    let tool = f.get("tool_name").and_then(|v| v.as_str()).unwrap_or("-");
    let fp = f
        .get("error_fingerprint")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    let sample = f
        .get("sample_summary")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    [
        format!("{count}x"),
        harness.to_string(),
        tool.to_string(),
        fp.to_string(),
        sample.to_string(),
    ]
}

fn format_stats_report(body: &serde_json::Value) -> String {
    let sessions = body
        .get("session_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let events = body
        .get("event_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let tools = body
        .get("tool_call_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let errors = body
        .get("error_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let in_tok = body
        .get("total_input_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let out_tok = body
        .get("total_output_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cache_tok = body
        .get("total_cache_read_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let raw_comp = body
        .get("total_raw_compressed_bytes")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0)
        .cast_unsigned();
    let raw_uncomp = body
        .get("total_raw_uncompressed_bytes")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0)
        .cast_unsigned();

    let ratio = if raw_comp > 0 && raw_uncomp > 0 {
        format!("{:.1}x", raw_uncomp as f64 / raw_comp as f64)
    } else {
        "-".into()
    };

    let mut out = String::new();
    out.push_str("Tapekeep Archive Stats\n");
    out.push_str(&format!("{}\n", "=".repeat(54)));
    out.push_str(&format!(
        "Sessions    : {sessions}  ({events} events, {tools} tool calls, {errors} errors)\n"
    ));
    out.push_str(&format!(
        "Tokens      : {} in | {} out | {} cache-read\n",
        format_compact_count(in_tok),
        format_compact_count(out_tok),
        format_compact_count(cache_tok)
    ));
    out.push_str(&format!(
        "Raw Storage : {} compressed / {} raw ({ratio})\n",
        format_human_bytes(raw_comp),
        format_human_bytes(raw_uncomp)
    ));
    if let Some(by_h) = body.get("by_harness").and_then(|v| v.as_array())
        && !by_h.is_empty()
    {
        out.push_str("\nBy harness:\n");
        for pair in by_h {
            if let Some(arr) = pair.as_array()
                && let (Some(h), Some(cnt)) = (
                    arr.first().and_then(|v| v.as_str()),
                    arr.get(1).and_then(|v| v.as_i64()),
                )
            {
                out.push_str(&format!("  {h:<16} {cnt} session(s)\n"));
            }
        }
    }
    out
}

struct ServiceInstallOptions {
    dry_run: bool,
    enable: bool,
    with_watcher: bool,
    interval_secs: u64,
    with_local_daemon: bool,
    port: u16,
    db_path: Option<PathBuf>,
    tapekeepd_bin: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct ServiceInstallOutcome {
    unit_names: Vec<String>,
    written_paths: Vec<PathBuf>,
    enabled: bool,
    enable_note: Option<String>,
    #[serde(skip_serializing)]
    rendered_units: Vec<(String, String)>,
}

fn render_systemd_watch_unit(
    tapekeep_exe: &Path,
    config_dir: &Path,
    state_dir: &Path,
    every: u64,
) -> String {
    let every = match every {
        EVERY_SECS => String::new(),
        every => format!(" --interval-secs {every}"),
    };
    format!(
        "[Unit]\nDescription=Tapekeep Passive AI Coding Harness Trace Collector\nAfter=network-online.target\n\n[Service]\nType=simple\nEnvironment={STARTED_BY}=service\nExecStart={} --config-dir {} --state-dir {} watch{every}\nRestart=on-failure\nRestartSec=5\nIOSchedulingClass=idle\nMemoryMax=128M\n\n[Install]\nWantedBy=default.target\n",
        systemd_program(tapekeep_exe),
        systemd_word(config_dir),
        systemd_word(state_dir)
    )
}

fn render_systemd_daemon_unit(tapekeepd_exe: &Path, db_path: &Path, port: u16) -> String {
    format!(
        "[Unit]\nDescription=Tapekeep Local Loopback Archive Server\nAfter=network.target\n\n[Service]\nType=simple\nEnvironment={STARTED_BY}=service\nExecStart={} --db {} serve --listen 127.0.0.1:{}\nRestart=on-failure\nRestartSec=3\nMemoryMax=512M\n\n[Install]\nWantedBy=default.target\n",
        systemd_program(tapekeepd_exe),
        systemd_word(db_path),
        port
    )
}

fn render_launchd_watch_plist(
    tapekeep_exe: &Path,
    config_dir: &Path,
    state_dir: &Path,
    every: u64,
) -> String {
    let every = match every {
        EVERY_SECS => String::new(),
        every => format!("<string>--interval-secs</string><string>{every}</string>"),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>org.agentoss.tapekeep.watch</string>
  <key>ProgramArguments</key><array>{}<string>--config-dir</string>{}<string>--state-dir</string>{}<string>watch</string>{every}</array>
  <key>EnvironmentVariables</key><dict><key>{STARTED_BY}</key><string>service</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Background</string>
</dict></plist>
"#,
        plist_string(tapekeep_exe),
        plist_string(config_dir),
        plist_string(state_dir)
    )
}

fn render_launchd_daemon_plist(tapekeepd_exe: &Path, db_path: &Path, port: u16) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>org.agentoss.tapekeep.daemon</string>
  <key>ProgramArguments</key><array>{}<string>--db</string>{}<string>serve</string><string>--listen</string><string>127.0.0.1:{}</string></array>
  <key>EnvironmentVariables</key><dict><key>{STARTED_BY}</key><string>service</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Background</string>
</dict></plist>
"#,
        plist_string(tapekeepd_exe),
        plist_string(db_path),
        port
    )
}

fn user_service_dir(config_dir: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join("Library/LaunchAgents")
    } else {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| config_dir.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("systemd/user")
    }
}

fn installed_user_service_paths(config_dir: &Path) -> Vec<PathBuf> {
    let dir = user_service_dir(config_dir);
    let names: &[&str] = if cfg!(target_os = "macos") {
        &[
            "org.agentoss.tapekeep.daemon.plist",
            "org.agentoss.tapekeep.watch.plist",
        ]
    } else {
        &["tapekeepd.service", "tapekeep-watch.service"]
    };
    names
        .iter()
        .map(|n| dir.join(n))
        .filter(|p| p.is_file())
        .collect()
}

fn install_user_services(
    opts: &ServiceInstallOptions,
    config_dir: &Path,
    state_dir: &Path,
) -> Result<ServiceInstallOutcome> {
    if cfg!(windows) {
        bail!(NO_WINDOWS_SERVICE);
    }
    let tapekeep_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("tapekeep"));
    let mut rendered_units = Vec::new();
    let mut unit_names = Vec::new();
    let mut programs = Vec::new();

    if opts.with_local_daemon {
        let daemon_bin = resolve_tapekeepd_bin(opts.tapekeepd_bin.clone());
        let db_path = opts
            .db_path
            .clone()
            .unwrap_or_else(|| state_dir.join("local-archive.db"));
        if cfg!(target_os = "macos") {
            let name = "org.agentoss.tapekeep.daemon.plist".to_string();
            rendered_units.push((
                name.clone(),
                render_launchd_daemon_plist(&daemon_bin, &db_path, opts.port),
            ));
            unit_names.push(name);
        } else {
            let name = "tapekeepd.service".to_string();
            rendered_units.push((
                name.clone(),
                render_systemd_daemon_unit(&daemon_bin, &db_path, opts.port),
            ));
            unit_names.push(name);
            programs.push(daemon_bin);
        }
    }

    if !opts.with_watcher {
    } else if cfg!(target_os = "macos") {
        let name = "org.agentoss.tapekeep.watch.plist".to_string();
        rendered_units.push((
            name.clone(),
            render_launchd_watch_plist(&tapekeep_exe, config_dir, state_dir, opts.interval_secs),
        ));
        unit_names.push(name);
    } else {
        let name = "tapekeep-watch.service".to_string();
        rendered_units.push((
            name.clone(),
            render_systemd_watch_unit(&tapekeep_exe, config_dir, state_dir, opts.interval_secs),
        ));
        unit_names.push(name);
        programs.push(tapekeep_exe);
    }

    if opts.dry_run {
        return Ok(ServiceInstallOutcome {
            unit_names,
            written_paths: Vec::new(),
            enabled: false,
            enable_note: None,
            rendered_units,
        });
    }

    let dir = user_service_dir(config_dir);
    fs::create_dir_all(&dir)?;
    let mut written_paths = Vec::new();
    let mut unchanged = Vec::new();
    let is_silent = opts.enable && service_manager::is_silent();
    for (name, body) in &rendered_units {
        let dest = dir.join(name);
        // why: a new file would start a service at a login that nobody expects, an old one needs the new port
        if is_silent && !dest.exists() {
            continue;
        }
        if fs::read_to_string(&dest).is_ok_and(|old| old == *body) {
            unchanged.push(dest.clone());
        }
        fs::write(&dest, body)?;
        written_paths.push(dest);
    }

    let mut enabled = false;
    let mut enable_note = None;

    if is_silent {
        let why = service_manager::no_service(opts.with_local_daemon);
        enable_note = Some(format!("{}. {}", why.message, why.hint));
    } else if let Some(program) = programs.iter().find(|p| systemd_refuses(p)) {
        enable_note = Some(format!(
            "the background service can't run from a folder with an apostrophe, a quotation mark or a backslash in its name ({}). {} instead.",
            program.display(),
            if opts.with_local_daemon {
                "Run `tapekeep up`"
            } else {
                "Keep `tapekeep watch` open"
            }
        ));
    } else if opts.enable {
        if cfg!(target_os = "macos") {
            let mut all_ok = true;
            for p in &written_paths {
                let label = p.file_stem().unwrap_or_default().to_string_lossy();
                // why: launchd refuses to load a service again that it has already, and keeps its old settings
                if service_manager::does(&["list", &label]) {
                    if unchanged.contains(p) {
                        continue;
                    }
                    service_manager::does(&["unload", &p.to_string_lossy()]);
                }
                all_ok &= service_manager::does(&["load", "-w", &p.to_string_lossy()]);
            }
            if all_ok {
                enabled = true;
            } else {
                enable_note = Some(format!(
                    "Run manually: {}",
                    written_paths
                        .iter()
                        .map(|p| {
                            quoting::command(&["launchctl", "load", "-w", &p.to_string_lossy()])
                        })
                        .collect::<Vec<_>>()
                        .join(" && ")
                ));
            }
        } else {
            if service_manager::does(&["daemon-reload"]) {
                let mut enable = vec!["enable", "--now"];
                enable.extend(unit_names.iter().map(String::as_str));
                match service_manager::ask(&enable) {
                    Ok(out) if out.status.success() => {
                        enabled = true;
                    }
                    Ok(out) => {
                        let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        enable_note = Some(format!(
                            "systemctl --user enable failed ({detail}); run: systemctl --user daemon-reload && systemctl --user enable --now {}",
                            unit_names.join(" ")
                        ));
                    }
                    Err(e) => {
                        enable_note = Some(format!(
                            "systemctl unavailable ({e}); run: systemctl --user daemon-reload && systemctl --user enable --now {}",
                            unit_names.join(" ")
                        ));
                    }
                }
            } else {
                enable_note = Some(format!(
                    "systemd --user session bus unavailable; run on your desktop session: systemctl --user daemon-reload && systemctl --user enable --now {}",
                    unit_names.join(" ")
                ));
            }
        }
    } else if !cfg!(target_os = "macos") {
        enable_note = Some(format!(
            "Enable with: systemctl --user daemon-reload && systemctl --user enable --now {}",
            unit_names.join(" ")
        ));
    }

    Ok(ServiceInstallOutcome {
        unit_names,
        written_paths,
        enabled,
        enable_note,
        rendered_units,
    })
}

// why: `up` records without the services too, so a folder it may not write to or a refusal is no reason to stop
fn try_user_services(
    opts: &ServiceInstallOptions,
    config_dir: &Path,
    state_dir: &Path,
) -> ServiceInstallOutcome {
    let mut outcome = install_user_services(opts, config_dir, state_dir).unwrap_or_else(|e| {
        ServiceInstallOutcome {
            unit_names: Vec::new(),
            written_paths: Vec::new(),
            enabled: false,
            enable_note: Some(format!("{e:#}")),
            rendered_units: Vec::new(),
        }
    });
    if !outcome.enabled && service_manager::works() {
        match remove_services(&outcome.written_paths) {
            Ok(_) => outcome.written_paths.clear(),
            Err(e) => eprintln!("tapekeep: a service file that is not in use stays: {e:#}"),
        }
    }
    outcome
}

// why: `launchctl unload -w` switches a service off for good, `systemctl stop` only until the next login
fn when_they_start_again(stopped: &[String]) -> &'static str {
    if !cfg!(target_os = "macos") {
        "They start again at your next login. `tapekeep service uninstall` ends that."
    } else if stopped.iter().any(|name| name.contains("daemon")) {
        "They stay off until you run `tapekeep up`."
    } else {
        "They stay off until you run `tapekeep service install --enable`."
    }
}

// why: two starts at once would each start a server
fn lock_the_start(state_dir: &Path) -> Result<fs::File> {
    let lock = fs::File::create(state_dir.join("up.lock"))?;
    if lock.try_lock().is_err() {
        eprintln!("Another `tapekeep` command is starting the server. Waiting for it.");
        lock.lock()?;
    }
    Ok(lock)
}

fn stop_user_services(config_dir: &Path) -> Vec<String> {
    stop_services(installed_user_service_paths(config_dir))
}

fn unreached_services(config_dir: &Path) -> Vec<String> {
    let installed = installed_user_service_paths(config_dir);
    if installed.is_empty() || !service_manager::is_silent() {
        return Vec::new();
    }
    let names = installed.iter().filter_map(|p| p.file_name());
    names.map(|n| n.to_string_lossy().into_owned()).collect()
}

fn stop_services(units: Vec<PathBuf>) -> Vec<String> {
    let mut stopped = Vec::new();
    for p in units {
        if !p.exists() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if cfg!(target_os = "macos") {
            let ok = service_manager::does(&["unload", "-w", &p.to_string_lossy()]);
            if ok {
                stopped.push(name.to_string());
            }
        } else {
            if service_manager::does(&["is-active", "--quiet", name])
                && service_manager::does(&["stop", name])
            {
                stopped.push(name.to_string());
            }
        }
    }
    stopped
}

async fn stop_local_server(
    config_dir: &Path,
    state_dir: &Path,
) -> std::result::Result<Option<u32>, CliError> {
    let saved = load_config(config_dir)
        .ok()
        .and_then(|cfg| cfg.local_archive);
    let db = saved.unwrap_or_else(|| state_dir.join("local-archive.db"));
    let http = build_pinned_client().map_err(map_anyhow_error)?;
    stop_server_of(&http, &db).await
}

fn uninstall_user_services(config_dir: &Path) -> Result<Vec<PathBuf>> {
    remove_services(&installed_user_service_paths(config_dir))
}

fn remove_services(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for p in paths {
        if cfg!(target_os = "macos") {
            service_manager::does(&["unload", "-w", &p.to_string_lossy()]);
        } else if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
            service_manager::does(&["disable", "--now", name]);
        }
        if p.exists() {
            fs::remove_file(p)?;
            removed.push(p.clone());
        }
    }
    if !cfg!(target_os = "macos") && !removed.is_empty() {
        service_manager::does(&["daemon-reload"]);
    }
    Ok(removed)
}

fn resolve_tapekeepd_bin(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    let bin_name = if cfg!(windows) {
        "tapekeepd.exe"
    } else {
        "tapekeepd"
    };
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name(bin_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(bin_name)
}

// why: a terminal sends Ctrl+C to the whole group, and a closed Windows console ends every program that shares it
fn outlive_ctrl_c(cmd: &mut ProcessCommand) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(
            cmd,
            CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
        );
    }
}

fn log_since(path: &Path, start: u64) -> String {
    let mut text = Vec::new();
    let _ = fs::File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(start))?;
        f.read_to_end(&mut text)
    });
    String::from_utf8_lossy(&text).into_owned()
}

fn parse_minted_token(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim() == "token"
        {
            let tok = v.trim();
            if tok.starts_with("tk_") {
                return Some(tok.to_string());
            }
        }
    }
    None
}

fn without_accents(name: &str) -> String {
    let mut plain = String::new();
    for c in name.nfd().filter(|c| !is_combining_mark(*c)) {
        match c {
            'ß' | 'ẞ' => plain.push_str("ss"),
            'æ' | 'Æ' => plain.push_str("ae"),
            'œ' | 'Œ' => plain.push_str("oe"),
            'þ' | 'Þ' => plain.push_str("th"),
            'ø' | 'Ø' => plain.push('o'),
            'ł' | 'Ł' => plain.push('l'),
            'đ' | 'Đ' | 'ð' | 'Ð' => plain.push('d'),
            'ı' => plain.push('i'),
            _ => plain.push(c),
        }
    }
    plain
}

fn system_user_name() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default()
}

fn explain_handle(user_name: &str, handle: &str) {
    let user_name = user_name.trim();
    if !user_name.is_empty() && !user_name.eq_ignore_ascii_case(handle) {
        println!(
            "Your user name {user_name:?} can't be a handle as it is, so yours is \"{handle}\".\n"
        );
    }
}

fn handle_from_user_name(user_name: &str) -> String {
    let is_allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let name = without_accents(user_name.trim());
    let mut handle = name.to_ascii_lowercase();
    if !name.chars().all(is_allowed) || name.starts_with('-') || name.len() > 32 {
        let parts = handle.split(|c| !is_allowed(c) || c == '-');
        let parts: Vec<_> = parts.filter(|part| !part.is_empty()).collect();
        handle = parts.join("-");
        handle.truncate(32);
        handle.truncate(handle.trim_end_matches('-').len());
    }
    if handle.len() < 2 {
        return "local".into();
    }
    handle
}

#[derive(Debug, Clone)]
pub(crate) struct GeneratedSignIn {
    pub handle: String,
    pub password: String,
    pub reset_command: String,
}

pub(crate) struct SignIn<'a> {
    pub user_name: &'a str,
    pub typed: Option<&'a str>,
    pub preset_password: Option<&'a str>,
    pub may_ask: bool,
    pub silent: bool,
    pub untold: Option<&'a UntoldSignIn>,
    pub generated: Option<&'a Mutex<Option<GeneratedSignIn>>>,
}

// why: nothing can show a new password again, so with `--json` it is printed even if `up` fails later
#[derive(Default)]
struct UntoldSignIn(Arc<Mutex<Option<serde_json::Value>>>);

impl UntoldSignIn {
    fn keep(&self, sign_in: serde_json::Value) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(sign_in);
    }

    fn take(&self) -> Option<serde_json::Value> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

impl Drop for UntoldSignIn {
    fn drop(&mut self) {
        tell_unfinished(&self.0);
    }
}

fn tell_unfinished(untold: &Mutex<Option<serde_json::Value>>) {
    let sign_in = untold.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(sign_in) = sign_in {
        let answer = serde_json::json!({ "completed": false, "sign_in": sign_in });
        println!("{answer:#}");
    }
}

const FIRST_IMPORT: &str = "Creating the archive and importing your existing sessions. With hundreds of sessions this takes a few minutes.";

fn create_local_archive(
    daemon_bin: &Path,
    db_path: &Path,
    sign_in: &SignIn<'_>,
) -> Result<Option<String>> {
    if db_path.exists() {
        return Ok(None);
    }
    let beside = |suffix: &str| {
        let mut name = db_path.file_name().unwrap_or_default().to_os_string();
        name.push(suffix);
        db_path.with_file_name(name)
    };
    if let Some(folder) = db_path.parent() {
        fs::create_dir_all(folder)?;
    }
    let lock = fs::File::create(beside(".lock"))?;
    lock.lock()?;
    if db_path.exists() {
        return Ok(None);
    }
    let unfinished_start = beside(".new-");
    if let Some(folder) = db_path.parent() {
        for old in fs::read_dir(folder)?.flatten().map(|f| f.path()) {
            if old
                .to_string_lossy()
                .starts_with(&*unfinished_start.to_string_lossy())
            {
                let _ = fs::remove_file(old);
            }
        }
    }
    // why: an interrupted `up` can leave its tapekeepd running, so every try has its own file
    let unfinished = beside(&format!(".new-{}", new_ulid()));
    let suggested = sign_in.typed.map_or_else(
        || handle_from_user_name(sign_in.user_name),
        ToString::to_string,
    );
    let choice = if let Some(preset) = sign_in.preset_password {
        Choice::Of(suggested.clone(), Some(preset.to_string()))
    } else if sign_in.may_ask {
        own_password::choose(&suggested, sign_in.typed.is_some())?
    } else {
        Choice::NobodyThere
    };
    let was_asked = choice != Choice::NobodyThere && sign_in.preset_password.is_none();
    let (handle, own) = match choice {
        Choice::Of(handle, own) => (handle, own),
        Choice::NobodyThere => (suggested, None),
        Choice::Stopped => {
            return Err(
                CliError::stopped("Nothing was created. The next start asks again.").into(),
            );
        }
    };
    let has_own = own.is_some();
    let password = own.unwrap_or_else(|| format!("tk-{}-{}", new_ulid(), new_ulid()));
    let init_out = ProcessCommand::new(daemon_bin)
        .arg("--db")
        .arg(&unfinished)
        .args(["init", "--handle", &handle, "--team", "local"])
        .env("TAPEKEEP_INIT_PASSWORD", &password)
        .output()
        .with_context(|| {
            format!(
                "failed to invoke '{}': build or install tapekeepd, or pass --tapekeepd <path>",
                daemon_bin.display()
            )
        })?;
    let part = |suffix: &str| {
        let mut name = unfinished.clone().into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    // why: on a full disk the content stays in the `-wal` file, and the archive without it is broken
    let cut_short = fs::metadata(part("-wal")).is_ok_and(|log| log.len() > 0);
    if cut_short || !init_out.status.success() {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(part(suffix));
        }
        let said = String::from_utf8_lossy(&init_out.stderr);
        if cut_short || said.contains("disk is full") {
            return Err(CliError::new(
                E_INTERNAL,
                format!(
                    "the disk is full, so no archive was created in {}",
                    db_path.parent().unwrap_or(db_path).display()
                ),
                "A new archive needs at least 1 MB, and your sessions need more. Free some space and run `tapekeep up` again.",
            )
            .into());
        }
        bail!("tapekeepd init failed: {}", said.trim());
    }
    // why: nothing can show this password again, so it comes before the archive counts as created
    if has_own {
        if !sign_in.silent {
            println!("  Saved login for {handle}.\n");
        }
    } else {
        let reset = quoting::command(&[
            &daemon_bin.to_string_lossy(),
            "--db",
            &db_path.to_string_lossy(),
            "reset-password",
            "--handle",
            &handle,
            "--password",
            quoting::NEW_PASSWORD,
        ]);
        if let Some(out) = sign_in.generated {
            *out.lock().unwrap_or_else(|e| e.into_inner()) = Some(GeneratedSignIn {
                handle: handle.clone(),
                password,
                reset_command: reset,
            });
        } else if let Some(untold) = sign_in.untold {
            untold.keep(serde_json::json!({
                "handle": handle,
                "password": password,
                "reset_command": reset,
            }));
        } else if !sign_in.silent {
            println!("  Local dashboard login (shown once, save it now):");
            println!("    handle   : {handle}");
            println!("    password : {password}");
            println!("    (Reset anytime via: {reset})\n");
        }
    }
    fs::rename(&unfinished, db_path)?;
    if !sign_in.silent && sign_in.untold.is_none() && !was_asked && sign_in.typed.is_none() {
        explain_handle(sign_in.user_name, &handle);
    }
    Ok(Some(handle))
}

fn mint_local_scoped_token(
    daemon_bin: &Path,
    db_path: &Path,
    handle: Option<&str>,
    scope: &str,
) -> Result<String> {
    // why: without a name the token gets the one that the archive's owner chose
    let handle: Vec<&str> = handle.into_iter().flat_map(|h| ["--handle", h]).collect();
    let mint = |more: &[&str]| {
        ProcessCommand::new(daemon_bin)
            .arg("--db")
            .arg(db_path)
            .args(["token", "mint"])
            .args(&handle)
            .args(["--scope", scope, "--team", "local"])
            .args(more)
            .output()
            .with_context(|| format!("invoke {} token mint", daemon_bin.display()))
    };
    let mut out = mint(&[])?;
    // why: an archive that was made with `tapekeepd init` has no team `local`, and an older tapekeepd does not know the flag
    if String::from_utf8_lossy(&out.stderr).contains("--create-team") {
        out = mint(&["--create-team"])?;
    }
    if !out.status.success() {
        bail!(
            "tapekeepd token mint failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_minted_token(&stdout)
        .ok_or_else(|| anyhow::anyhow!("tapekeepd token mint output missing token line"))
}

fn logs_after_telemetry(cfg: &ClientConfig, imported: &[String]) -> Vec<String> {
    if imported.is_empty() {
        return Vec::new();
    }
    let logs = discover_all(&capture_settings(cfg).discovery).sources;
    let has_log = |id: &&String| logs.iter().any(|log| log.is_log_of(id));
    imported.iter().filter(has_log).cloned().collect()
}

fn capture_settings(cfg: &ClientConfig) -> otlp_rx::CaptureSettings {
    let (roots, dirs) = (&cfg.workspace_roots, &cfg.harness_dirs);
    otlp_rx::CaptureSettings {
        namespace: cfg.namespace.clone(),
        server: server_id(cfg),
        send_from: cfg.send_from,
        allowed_repos: (!cfg.capture_all_repos).then(|| cfg.allowed_repos.clone()),
        discovery: build_discovery_config(roots, &[], dirs, &BTreeMap::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tapekeep_schema::{BatchEnvelope, IngestAck, WIRE_SCHEMA_VERSION};

    #[test]
    fn show_joins_the_pages_of_a_long_session() {
        let page = |uids: &[&str]| {
            serde_json::json!({
                "session": { "session_uid": "ses_long" },
                "events": uids.iter().map(|u| serde_json::json!({ "event_uid": u })).collect::<Vec<_>>(),
            })
        };
        let mut body = serde_json::Value::Null;
        assert_eq!(append_session_page(&mut body, page(&["a", "b"])), 2);
        assert_eq!(append_session_page(&mut body, page(&["c"])), 1);
        assert_eq!(append_session_page(&mut body, page(&[])), 0);
        assert_eq!(body, page(&["a", "b", "c"]));
    }

    #[test]
    fn show_hides_empty_records_and_says_how_to_see_them() {
        let body = |blank: usize| {
            let mut events = vec![
                serde_json::json!({ "seq_num": 1, "event_kind": "user_msg", "text_body": "hello" }),
                serde_json::json!({ "seq_num": 2, "event_kind": "assistant_msg", "text_body": "" }),
                serde_json::json!({ "seq_num": 3, "event_kind": "meta", "text_body": "task_started" }),
                serde_json::json!({ "seq_num": 4, "event_kind": "meta", "error_summary": "overloaded" }),
                serde_json::json!({ "seq_num": 5, "event_kind": "meta", "tool_name": "Bash" }),
            ];
            events.extend((0..blank).map(|i| {
                serde_json::json!({ "seq_num": 6 + i, "event_kind": "meta", "text_body": " \n", "raw_verbatim_json": "{}" })
            }));
            serde_json::json!({ "session": { "session_uid": "ses_1" }, "events": events })
        };
        let rows = |text: &str| text.lines().filter(|l| l.starts_with('#')).count();

        let short = format_session_detail(&body(22), false, false);
        assert_eq!(rows(&short), 5, "{short}");
        assert!(
            short.ends_with("\n22 empty records hidden. To see them: tapekeep show ses_1 --all\n")
        );
        assert!(format_session_detail(&body(1), false, false).contains("\n1 empty record hidden."));
        assert!(!format_session_detail(&body(0), false, false).contains("hidden"));
        for (raw, all) in [(false, true), (true, false)] {
            let full = format_session_detail(&body(22), raw, all);
            assert_eq!(rows(&full), 27, "{full}");
            assert!(!full.contains("hidden"), "{full}");
        }
    }

    #[test]
    fn cells_lose_escape_codes_before_they_are_cut() {
        assert_eq!(trunc_cell("\x1b[31mred", 20), "[31mred");
        assert_eq!(trunc_cell("a\x1b]52;c;eA==\x07 b", 40), "a]52;c;eA== b");
        assert_eq!(trunc_cell("\x1b\x1b\x1babc", 3), "abc");
    }

    #[test]
    fn ingest_help_shows_a_line_that_works_and_where_the_fields_are() {
        let help = <Cli as clap::CommandFactory>::command()
            .find_subcommand_mut("ingest")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(help.contains("docs/guide.md") && !help.contains("README"));
        let line = help.lines().find(|l| l.trim().starts_with('{')).unwrap();
        let mut lines = JsonLines::new("ns", None);
        lines.add_line(line.trim().as_bytes());
        assert!(lines.skipped.is_empty(), "{line}");
        assert_eq!((lines.untimed, lines.take().1.len()), (0, 1));
        let guide = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/guide.md");
        let guide = fs::read_to_string(guide).unwrap();
        assert!(guide.contains("\n## Import your own sessions\n"));
    }

    #[test]
    fn search_takes_plain_words_or_query_but_not_both() {
        let text = |args: &[&str]| match Cli::try_parse_from(args).map(|c| c.cmd) {
            Ok(Command::Search { words, query, .. }) => search_text(&words, query),
            _ => Some("refused".into()),
        };
        assert_eq!(
            text(&["tapekeep", "search", "login", "bug"]).unwrap(),
            "login bug"
        );
        assert_eq!(
            text(&["tapekeep", "search", "--query", "login"]).unwrap(),
            "login"
        );
        assert_eq!(text(&["tapekeep", "search"]), None);
        assert_eq!(
            text(&["tapekeep", "search", "a", "--query", "b"]).unwrap(),
            "refused"
        );
    }

    #[test]
    fn only_a_version_error_asks_for_an_upgrade() {
        for (text, code) in [
            ("sqlite error: locking protocol", E_INTERNAL),
            ("batch of 4261 events failed", E_INTERNAL),
            (
                "HTTP 426: unsupported protocol version '2'",
                E_PROTOCOL_MISMATCH,
            ),
        ] {
            assert_eq!(map_anyhow_error(text).code, code, "{text}");
        }
    }

    #[test]
    fn usage_and_connection_errors_say_what_went_wrong() {
        let err = Cli::try_parse_from(["tapekeep", "show"]).err().unwrap();
        let err = usage_error(&err);
        assert_eq!(err.exit_code(), 2);
        assert!(err.message.contains("<SESSION_UID>"), "{}", err.message);
        let down =
            map_anyhow_error("error sending request for url (http://127.0.0.1:4040/v1/stats)");
        assert_eq!(down.code, E_SERVER_UNREACHABLE);
        assert_eq!(canonical_harness("claude").unwrap(), "claude-code");
        assert_eq!(canonical_harness("emacs").unwrap_err().code, E_USAGE);
    }

    #[test]
    fn a_certificate_problem_is_found_under_the_general_error() {
        let refused = io::Error::other("invalid peer certificate: UnknownIssuer");
        let err = anyhow::Error::new(refused).context("error sending request");
        assert_eq!(
            untrusted_certificate(err.as_ref()).as_deref(),
            Some("invalid peer certificate: UnknownIssuer")
        );
        let down = anyhow::Error::new(io::Error::other("refused")).context("error sending request");
        assert!(untrusted_certificate(down.as_ref()).is_none());
    }

    #[test]
    fn only_a_closed_pipe_may_cut_the_output_short() {
        assert!(print_failed(&Ok(())).is_none());
        assert!(print_failed(&Err(io::ErrorKind::BrokenPipe.into())).is_none());
        assert!(print_failed(&Err(io::ErrorKind::StorageFull.into())).is_some());
    }

    #[test]
    fn show_names_the_chat_above_and_the_sub_agents_below() {
        let named = |uid: &str| serde_json::json!({ "session_uid": uid, "title": format!("T {uid}"), "event_count": 3 });
        let session = |parent: serde_json::Value, link: serde_json::Value| serde_json::json!({ "session_uid": "ses_x", "parent_session_uid": parent, "parent_link": link });
        let none = serde_json::Value::Null;
        let shown = |session: serde_json::Value, family: serde_json::Value, all: bool| {
            format_family(
                &serde_json::json!({ "session": session, "family": family }),
                all,
            )
        };
        let nobody = serde_json::json!({ "parents": [], "sub_agents": [], "forks": [] });
        assert_eq!(
            shown(session(none.clone(), none.clone()), nobody.clone(), false),
            ""
        );
        assert_eq!(
            shown(session(none.clone(), none.clone()), none.clone(), false),
            ""
        );

        let above = serde_json::json!({ "parents": [named("ses_top"), named("ses_mid")] });
        let deep = shown(session("ses_mid".into(), "sub_agent".into()), above, false);
        assert_eq!(
            deep,
            "Part of : sub-agent of ses_mid (T ses_mid)\nTop chat: ses_top (T ses_top)\n"
        );
        let hidden = shown(session(none.clone(), "sub_agent".into()), nobody, false);
        assert!(
            hidden.contains("not here, or that you may not open"),
            "{hidden}"
        );
        let fork = shown(
            session("ses_old".into(), "fork".into()),
            none.clone(),
            false,
        );
        assert_eq!(fork, "Part of : fork of ses_old\n");

        let agents: Vec<_> = (0..25).map(|n| named(&format!("ses_{n:02}"))).collect();
        let below =
            serde_json::json!({ "parents": [], "sub_agents": agents, "forks": [named("ses_f")] });
        let short = shown(session(none.clone(), none.clone()), below.clone(), false);
        assert_eq!(short.matches("entries").count(), SHOW_RELATIVES + 1);
        assert!(short.contains("and 5 more. To see them: tapekeep show ses_x --all"));
        let long = shown(session(none.clone(), none), below, true);
        assert_eq!(long.matches("entries").count(), 26);
        assert!(!long.contains("more. To see them"));
    }

    #[test]
    fn search_marks_sub_agents_and_forks() {
        let table = format_search_table(&serde_json::json!([
            { "session_uid": "ses_1", "title": "Look", "parent_link": "sub_agent" },
            { "session_uid": "ses_2", "title": "Try", "parent_link": "fork" },
            { "session_uid": "ses_3", "title": "Plan" },
        ]));
        let ends: Vec<_> = ["[sub-agent] Look", "[fork] Try", " Plan"].into();
        for (line, end) in table.lines().skip(2).zip(ends) {
            assert!(line.ends_with(end), "{line}");
        }
    }

    #[test]
    fn search_table_shows_ids_that_show_accepts() {
        let uid = "ses_3af92455514ed975cc6a7a4ceb80227d";
        let table = format_search_table(&serde_json::json!([
            { "session_uid": uid, "harness": "codex" },
        ]));
        assert!(table.lines().nth(2).unwrap().starts_with(uid));
    }

    #[test]
    fn search_table_notes_when_more_results_match() {
        let uid = "ses_3af92455514ed975cc6a7a4ceb80227d";
        let rows = serde_json::json!([
            { "session_uid": uid, "harness": "codex" },
            { "session_uid": "ses_2", "harness": "claude-code" },
        ]);
        let exact = format_search_table_with_more(&rows, false);
        assert!(exact.contains("2 session(s). Inspect one: tapekeep show"));
        assert!(!exact.contains("pass --limit"));

        let capped = format_search_table_with_more(&rows, true);
        assert!(capped.contains("2 session(s) shown (more match; pass --limit <N> to see more)."));
        assert!(capped.contains(&format!("Inspect one: tapekeep show {uid}")));
    }

    #[test]
    fn root_help_groups_every_visible_command_without_affecting_subcommands() {
        let mut cli = <Cli as clap::CommandFactory>::command();
        let rendered = cli.render_help().to_string();
        for heading in ["Get Started:", "Manage:", "tapekeep help --all"] {
            assert!(
                rendered.contains(heading),
                "missing {heading} in:\n{rendered}"
            );
        }
        assert!(
            rendered.lines().count() <= 18,
            "main help should fit in an 18-line pane (got {} lines):\n{rendered}",
            rendered.lines().count()
        );
        let visible: BTreeSet<&str> = cli
            .get_subcommands()
            .filter(|c| !c.is_hide_set())
            .map(clap::Command::get_name)
            .collect();

        fn extract_listed(text: &str) -> BTreeSet<&str> {
            let mut listed = BTreeSet::new();
            let mut in_group = false;
            for line in text.lines() {
                if matches!(
                    line,
                    "Get Started:"
                        | "Manage:"
                        | "Start here:"
                        | "Every day:"
                        | "Connect & fix:"
                        | "More commands:"
                ) {
                    in_group = true;
                    continue;
                }
                if line.is_empty() || !line.starts_with("  ") {
                    in_group = false;
                    continue;
                }
                if in_group {
                    let name = line.split_whitespace().next().unwrap();
                    assert!(
                        listed.insert(name),
                        "duplicate command in root help: {name}"
                    );
                }
            }
            listed
        }

        let short_listed = extract_listed(&rendered);
        assert!(
            short_listed.is_subset(&visible),
            "main help lists unknown command(s): {:?}",
            short_listed.difference(&visible).collect::<Vec<_>>()
        );
        assert!(
            short_listed.len() < visible.len(),
            "main help should stay pruned relative to help --all"
        );

        let all_rendered = <Cli as clap::CommandFactory>::command()
            .help_template(ROOT_ALL_HELP_TEMPLATE)
            .render_help()
            .to_string();
        let all_listed = extract_listed(&all_rendered);
        assert!(
            all_listed.contains("help"),
            "help --all should list built-in help"
        );
        assert_eq!(
            all_listed, visible,
            "help --all must stay in exact sync with Command"
        );

        let export_help = cli
            .find_subcommand_mut("export")
            .expect("export subcommand")
            .render_help()
            .to_string();
        assert!(export_help.contains("--out"), "{export_help}");
        assert!(!export_help.contains("Get Started:"), "{export_help}");
    }

    #[test]
    fn resolve_demo_port_uses_explicit_or_falls_back_when_default_busy() {
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let busy_port = held.local_addr().unwrap().port();
        assert_eq!(resolve_demo_port_for(None, busy_port), (0, true));
        assert_eq!(
            resolve_demo_port_for(Some(busy_port), busy_port),
            (busy_port, false)
        );
        drop(held);

        // why: port 0 always binds an open loopback port without racing parallel tests
        assert_eq!(resolve_demo_port_for(None, 0), (0, false));
        assert_eq!(
            resolve_demo_port_with(None, DEFAULT_PORT, |_| true),
            (DEFAULT_PORT, false)
        );
        assert_eq!(
            resolve_demo_port_with(None, DEFAULT_PORT, |_| false),
            (0, true)
        );
        assert_eq!(
            resolve_demo_port_with(Some(8888), DEFAULT_PORT, |_| false),
            (8888, false)
        );
    }

    #[test]
    fn matching_repo_suggestions_finds_host_prefixed_and_case_variants() {
        let stored: BTreeSet<String> = [
            "github.com/acme/orders-api",
            "github.com/acme/billing",
            "gitlab.com/acme/orders-api",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(
            matching_repo_suggestions("acme/orders-api", &stored),
            vec![
                "github.com/acme/orders-api".to_string(),
                "gitlab.com/acme/orders-api".to_string(),
            ]
        );
        assert_eq!(
            matching_repo_suggestions("billing", &stored),
            vec!["github.com/acme/billing".to_string()]
        );
        assert_eq!(
            matching_repo_suggestions("GITHUB.COM/ACME/BILLING", &stored),
            vec!["github.com/acme/billing".to_string()]
        );
        assert!(matching_repo_suggestions("github.com/acme/billing", &stored).is_empty());
        assert!(matching_repo_suggestions("no-such-repo", &stored).is_empty());

        let single = format_repo_hint("billing", &["github.com/acme/billing".into()]);
        assert_eq!(
            single,
            "Note: 0 sessions matched --repo billing. Did you mean --repo github.com/acme/billing?"
        );
        let safe = format_repo_hint("bad\x1b[31m", &["github.com/acme/ok\x07".into()]);
        assert!(!safe.contains(['\x1b', '\x07']), "{safe:?}");
    }

    #[test]
    fn transport_guard_rejects_non_loopback_http_and_allows_loopback_and_https() {
        assert!(validate_server_url("http://127.0.0.1:7620").is_ok());
        assert!(validate_server_url("http://localhost:7620").is_ok());
        assert!(validate_server_url("http://[::1]:7620").is_ok());
        assert!(validate_server_url("https://traces.internal:7620").is_ok());
        assert!(validate_server_url("http://traces.internal:7620").is_err());
        assert!(validate_server_url("http://192.0.2.5:7620").is_err());
    }

    #[test]
    fn parses_minted_token_output_strictly() {
        let tok = format!("tk_ing_{}", "a".repeat(8));
        let sample = format!("token_id: tok_123\nscope   : ingest\ntoken   : {tok}\n");
        assert_eq!(parse_minted_token(&sample).as_deref(), Some(tok.as_str()));
        assert!(parse_minted_token("token_id: tok_123\n").is_none());
    }

    #[test]
    fn legacy_config_toml_without_harness_dirs_loads_cleanly() {
        let legacy = r#"
client_id = "cli_01JLEGACY"
host_label = "devbox"
namespace = "default"
server_url = "https://vault.internal:7620"
capture_all_repos = true
allowed_repos = []
"#;
        let parsed: ClientConfig = toml::from_str(legacy).expect("legacy config parses");
        assert!(parsed.harness_dirs.is_empty());
        assert!(parsed.workspace_roots.is_empty());
        assert!(!parsed.feedback_enabled);
    }

    #[test]
    fn parses_harness_dir_flags_and_merges_with_config() {
        let cli_dirs = parse_cli_harness_dirs(
            &[
                PathBuf::from("/home/dev/claude-work"),
                PathBuf::from("/home/dev/claude-personal"),
            ],
            &[
                "claude=/home/dev/claude-alt".into(),
                "codex=/opt/codex-team".into(),
                "copilot=/opt/vscodium/User".into(),
                "amp=/opt/amp-work".into(),
                "goose=/opt/goose-work".into(),
                "roo=/opt/roo-tasks".into(),
                "kilo=/opt/kilo-tasks".into(),
                "pi=/opt/pi-work".into(),
            ],
        )
        .expect("parse harness dirs");
        assert_eq!(cli_dirs["claude-code"].len(), 3);
        // why: on Windows "/opt/x" gets the drive of the current folder, as in D:\opt\x
        let at = |dir: &str| vec![std::path::absolute(dir).unwrap()];
        assert_eq!(cli_dirs["codex"], at("/opt/codex-team"));
        assert_eq!(cli_dirs["copilot"], at("/opt/vscodium/User"));
        assert_eq!(cli_dirs["amp"], at("/opt/amp-work"));
        assert_eq!(cli_dirs["goose"], at("/opt/goose-work"));
        assert_eq!(cli_dirs["cline"].len(), 2);
        assert_eq!(cli_dirs["pi"], at("/opt/pi-work"));

        let mut saved = BTreeMap::new();
        merge_harness_dirs(&mut saved, &cli_dirs);
        merge_harness_dirs(&mut saved, &cli_dirs);
        assert_eq!(saved["claude-code"].len(), 3);
        assert!(parse_cli_harness_dirs(&[], &["missing-equals".into()]).is_err());
        assert!(parse_cli_harness_dirs(&[], &["unknown=/tmp/x".into()]).is_err());
    }

    #[test]
    fn a_full_disk_gets_advice_about_the_disk() {
        for said in [
            "upload queue database: database or disk is full",
            "tapekeepd init failed: error: disk I/O error",
        ] {
            let err = map_anyhow_error(said);
            assert!(err.hint.contains("Free some space"), "{}", err.hint);
        }
    }

    #[test]
    fn systemd_unit_generation_for_watch_and_local_daemon() {
        let watch = render_systemd_watch_unit(
            Path::new("/usr/local/bin/tapekeep"),
            Path::new("/home/dev/.config/tapekeep"),
            Path::new("/home/dev/.local/state/tapekeep"),
            EVERY_SECS,
        );
        assert!(watch.contains("ExecStart=/usr/local/bin/tapekeep --config-dir /home/dev/.config/tapekeep --state-dir /home/dev/.local/state/tapekeep watch\n"));
        let [program, config, state] = ["/p", "/c", "/s"].map(Path::new);
        let slower = render_systemd_watch_unit(program, config, state, 30);
        assert!(slower.contains(" watch --interval-secs 30\n"));
        assert!(watch.contains("Restart=on-failure"));

        let daemon = render_systemd_daemon_unit(
            Path::new("/usr/local/bin/tapekeepd"),
            Path::new("/home/dev/.local/state/tapekeep/local-archive.db"),
            7620,
        );
        assert!(daemon.contains("ExecStart=/usr/local/bin/tapekeepd --db /home/dev/.local/state/tapekeep/local-archive.db serve --listen 127.0.0.1:7620"));
    }

    #[test]
    fn wire_v1_frozen_payload_and_unknown_future_fields_deserialize_cleanly() {
        let ruleset_hex = "a".repeat(64);
        let frozen_v1_batch = format!(
            r#"{{
              "schema_version": 1,
              "client_id": "cli_01JWIRECOMPAT000000000000",
              "host_label": "ubuntu-dev",
              "future_envelope_hint": "ignored-by-v1",
              "redaction_proof": {{
                "checked": true,
                "redactor_version": "0.1.0",
                "ruleset_sha256": "{ruleset_hex}",
                "counts": {{"anthropic_key": 1}},
                "future_proof_field": 42
              }},
              "sessions": [{{
                "session_uid": "ses_0123456789abcdef0123456789abcdef",
                "harness": "claude-code",
                "external_session_id": "ext-ses-1",
                "parent_session_uid": null,
                "title": "Fix WAL retry",
                "repo_slug": "github.com/acme/api",
                "git_branch": "main",
                "cwd_hash": "deadbeef12345678",
                "primary_model": "claude-sonnet-4-5",
                "visibility": "team",
                "started_at": "2026-12-21T10:00:00Z",
                "future_session_meta": {{"profile": "claude-work"}}
              }}],
              "events": [{{
                "event_uid": "evt_0123456789abcdef0123456789abcdef",
                "session_uid": "ses_0123456789abcdef0123456789abcdef",
                "seq_num": 1,
                "parent_event_uid": null,
                "event_kind": "assistant_msg",
                "role": "assistant",
                "model": "claude-sonnet-4-5",
                "occurred_at": "2026-12-21T10:00:01Z",
                "text_body": "Patched retry loop",
                "tool_call": null,
                "usage": {{
                  "dedup_key": "claude-code:ext-ses-1:msg_1",
                  "input_tokens": 1200,
                  "output_tokens": 300,
                  "cache_read_tokens": 900,
                  "cache_write_tokens": 0,
                  "reasoning_tokens": 0
                }},
                "files_touched": [{{"path_rel": "src/retry.rs", "op": "edit"}}],
                "redaction_count": 1,
                "raw_verbatim_json": "{{\"type\":\"assistant\"}}",
                "future_event_tag": true
              }}]
            }}"#
        );

        let batch: BatchEnvelope =
            serde_json::from_str(&frozen_v1_batch).expect("frozen v1 batch deserializes");
        batch.validate().expect("frozen v1 batch validates");
        assert_eq!(batch.schema_version, WIRE_SCHEMA_VERSION);
        assert_eq!(batch.sessions.len(), 1);
        assert_eq!(batch.sessions[0].harness, HarnessKind::ClaudeCode);
        assert_eq!(batch.events.len(), 1);
        assert_eq!(
            batch.events[0].usage.as_ref().unwrap().cache_read_tokens,
            900
        );

        let ack_json = r#"{"batch_idempotency_key":"bat_abc","accepted":1,"deduplicated":0,"batch_replayed":false,"future_ack_note":"ok"}"#;
        let ack: IngestAck = serde_json::from_str(ack_json).expect("v1 ack deserializes");
        assert_eq!(ack.accepted, 1);
        assert!(!ack.batch_replayed);
    }

    #[test]
    fn all_repos_is_not_taken_along_to_another_server() {
        let dir = tempfile::tempdir().unwrap();
        let team = |feedback_enabled| ClientConfig {
            server_url: Some("https://team.example".into()),
            token: Some("t".into()),
            allowed_repos: vec!["acme/app".into()],
            feedback_enabled,
            ..ClientConfig::default()
        };
        let mut own = ClientConfig {
            server_url: Some("http://127.0.0.1:7620".into()),
            local_archive: Some("/data/archive.db".into()),
            token: Some("own".into()),
            ..ClientConfig::default()
        };
        let own_id = server_id(&own);
        let mut live = own.clone();
        let mut reload = |saved: &ClientConfig| {
            save_config(dir.path(), saved).unwrap();
            let folders = BTreeMap::new();
            refresh_live_watch_config(dir.path(), &mut live, Some(&own_id), &folders, &mut None);
            live.capture_all_repos
        };
        assert_eq!(
            [team(false), team(true)].each_ref().map(&mut reload),
            [false; 2]
        );
        own.feedback_enabled = true;
        assert!(reload(&own));
    }

    #[test]
    fn the_own_archive_takes_every_repo_only_without_a_list() {
        for (listed, saved_all, takes_all) in [
            (&[][..], false, true),
            (&[], true, true),
            (&["acme/app"], false, false),
            (&["acme/app"], true, true),
        ] {
            let mut cfg = ClientConfig {
                capture_all_repos: saved_all,
                allowed_repos: listed.iter().map(ToString::to_string).collect(),
                ..ClientConfig::default()
            };
            cfg.take_all_repos_without_a_list();
            assert_eq!(cfg.capture_all_repos, takes_all, "{listed:?} {saved_all}");
        }
    }

    #[test]
    fn completions_name_every_command() {
        let cli = <Cli as clap::CommandFactory>::command();
        let shown = cli.get_subcommands().filter(|c| !c.is_hide_set());
        let expected: BTreeSet<&str> = shown.map(clap::Command::get_name).collect();
        let between = |script: &'static str, start: &str, end: &str| {
            let (_, rest) = script.split_once(start).unwrap();
            rest.split_once(end).unwrap().0
        };
        let bash = between(render_completions("bash").unwrap(), "local cmds=\"", "\"");
        let fish = between(render_completions("fish").unwrap(), "for cmd in ", "\n");
        let zsh = between(render_completions("zsh").unwrap(), "cmds=(\n", "\n  )");
        let zsh = zsh.lines().map(|line| {
            let (name, about) = line.trim().trim_matches('\'').split_once(':').unwrap();
            assert!(!about.is_empty(), "{line}");
            name
        });
        for (shell, names) in [
            ("bash", bash.split_whitespace().collect::<Vec<_>>()),
            ("fish", fish.split_whitespace().collect()),
            ("zsh", zsh.collect()),
        ] {
            assert_eq!(names.len(), expected.len(), "{shell}: {names:?}");
            assert_eq!(
                names.into_iter().collect::<BTreeSet<_>>(),
                expected,
                "{shell}"
            );
        }
    }

    #[test]
    fn harnesses_add_remove_and_live_watch_config_hot_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = ClientConfig::default();
        let p1 = PathBuf::from("/home/dev/claude-work");
        let p2 = PathBuf::from("/home/dev/claude-personal");
        assert!(add_harness_path_to_config(
            &mut cfg,
            HarnessKind::ClaudeCode,
            &p1
        ));
        assert!(!add_harness_path_to_config(
            &mut cfg,
            HarnessKind::ClaudeCode,
            &p1
        ));
        assert!(add_harness_path_to_config(
            &mut cfg,
            HarnessKind::ClaudeCode,
            &p2
        ));
        assert_eq!(cfg.harness_dirs["claude-code"].len(), 2);

        save_config(dir.path(), &cfg).unwrap();
        let mut live = ClientConfig::default();
        let mut last_mtime = None;
        refresh_live_watch_config(
            dir.path(),
            &mut live,
            None,
            &BTreeMap::new(),
            &mut last_mtime,
        );
        assert_eq!(
            live.harness_dirs["claude-code"],
            vec![p1.clone(), p2.clone()]
        );

        assert!(remove_harness_path_from_config(
            &mut cfg,
            HarnessKind::ClaudeCode,
            &p1
        ));
        assert!(!remove_harness_path_from_config(
            &mut cfg,
            HarnessKind::ClaudeCode,
            &p1
        ));
        assert_eq!(cfg.harness_dirs["claude-code"], vec![p2]);
    }

    #[test]
    fn a_config_reload_never_pairs_a_token_with_another_server() {
        let reload = |url: Option<&str>, token: Option<&str>| {
            let dir = tempfile::tempdir().unwrap();
            let pair = |url: Option<&str>, token: Option<&str>| ClientConfig {
                server_url: url.map(str::to_string),
                token: token.map(str::to_string),
                ..ClientConfig::default()
            };
            save_config(dir.path(), &pair(url, token)).unwrap();
            let mut live = pair(Some("https://cli.example"), Some("cli"));
            refresh_live_watch_config(dir.path(), &mut live, None, &BTreeMap::new(), &mut None);
            (live.server_url.unwrap(), live.token)
        };
        let cli = ("https://cli.example".to_string(), Some("cli".to_string()));
        assert_eq!(reload(None, None), cli);
        assert_eq!(reload(None, Some("disk")), cli);
        assert_eq!(reload(Some("https://cli.example"), None), cli);
        assert_eq!(
            reload(Some("https://disk.example"), None),
            ("https://disk.example".to_string(), None)
        );
    }

    #[tokio::test]
    async fn read_token_resolution_blocks_ingest_only_and_prefers_read_token() {
        let http = build_pinned_client().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = ClientConfig {
            server_url: Some("http://127.0.0.1:7620".into()),
            token: Some("tk_ing_demo123456".into()),
            read_token: None,
            ..ClientConfig::default()
        };
        save_config(dir.path(), &cfg).unwrap();

        let err = resolve_remote_for_read(&http, dir.path(), None, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, E_FORBIDDEN);
        assert!(err.hint.contains("--read-token"));

        cfg.read_token = Some("tk_exp_demo987654".into());
        save_config(dir.path(), &cfg).unwrap();
        let (url, tok) = resolve_remote_for_read(&http, dir.path(), None, None)
            .await
            .unwrap();
        assert_eq!(url, "http://127.0.0.1:7620");
        assert_eq!(tok, "tk_exp_demo987654");

        // why: explicit --token always wins over saved read_token
        let (_, override_tok) =
            resolve_remote_for_read(&http, dir.path(), None, Some("tk_rd_override".into()))
                .await
                .unwrap();
        assert_eq!(override_tok, "tk_rd_override");
    }

    #[test]
    fn human_cli_formatters_render_tables_and_stats_cleanly() {
        let sessions = serde_json::json!([{
            "session_uid": "ses_0123456789abcdef",
            "harness": "claude-code",
            "actor_handle": "kwalsh",
            "repo_slug": "github.com/acme/api",
            "event_count": 14,
            "error_count": 2,
            "input_tokens": 12000,
            "output_tokens": 3000,
            "cache_read_tokens": 45000,
            "title": "Fix SQLite WAL retry"
        }]);
        let table = format_search_table(&sessions);
        assert!(table.contains("SESSION UID"));
        assert!(table.contains("@kwalsh"));
        assert!(table.contains("60.0K"));
        assert!(table.contains("tapekeep show ses_0123456789abcdef"));

        let stats = serde_json::json!({
            "session_count": 3,
            "event_count": 42,
            "tool_call_count": 11,
            "error_count": 2,
            "total_input_tokens": 5000,
            "total_output_tokens": 1200,
            "total_cache_read_tokens": 30000,
            "total_raw_compressed_bytes": 1000,
            "total_raw_uncompressed_bytes": 8000,
            "by_harness": [["claude-code", 2], ["copilot", 1]]
        });
        let rendered = format_stats_report(&stats);
        assert!(rendered.contains("8.0x"));
        assert!(rendered.contains("claude-code"));
    }

    #[test]
    fn write_private_file_sets_and_tightens_owner_only_mode() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("export.jsonl");
        write_private_file(&fresh, b"{\"ok\":true}\n").unwrap();
        assert_eq!(fs::read(&fresh).unwrap(), b"{\"ok\":true}\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let wider = dir.path().join("existing.jsonl");
            fs::write(&wider, b"old").unwrap();
            fs::set_permissions(&wider, fs::Permissions::from_mode(0o644)).unwrap();
            write_private_file(&wider, b"new").unwrap();
            let tightened = fs::metadata(&wider).unwrap().permissions().mode() & 0o777;
            assert_eq!(tightened, 0o600);
            assert_eq!(fs::read(&wider).unwrap(), b"new");

            write_private_file(Path::new("/dev/null"), b"ignored").unwrap();
        }
    }
}
