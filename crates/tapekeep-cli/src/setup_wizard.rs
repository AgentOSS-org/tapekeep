//! Interactive step-by-step setup TUI (`tapekeep setup`).
//!
//! Guides a person through inspecting detected sessions, customizing archive mode, sign-in,
//! repo/folder capture, port, and background recording, watching live import & redaction,
//! and optionally connecting AI coding clients via MCP — all inside a flicker-free 16-row
//! alternate-screen frame with 1-Enter happy path and clean non-interactive / Windows fallbacks.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use chrono::Utc;
use clap::Args;
use tapekeep_harnesses::harness_display_name;
use tapekeep_schema::account::{MIN_PASSWORD_BYTES, is_valid_handle};
use tapekeep_schema::own_server::StartedBy;
use tapekeep_schema::{
    E_AUTH_REQUIRED, E_FORBIDDEN, E_INTERNAL, E_SERVER_UNREACHABLE, HarnessKind, PROTOCOL_HEADER,
    PROTOCOL_VERSION,
};
use tapekeep_spool::{Limits, Queue, QueueStatus};

use crate::amp::AmpServer;
use crate::audit::Expiry;
use crate::background::{self, Recorder};
use crate::collect::{Collecting, Progress, logs_to_read, server_id};
use crate::first_run::{self, Facts, FactsSnapshot, SilenceGuard, dollars, number};
use crate::local_server::{DEFAULT_PORT, Places, ServiceStart, Start, UP, service_starts};
use crate::mcp_config::{self, CLIENTS, McpClient, McpEntry, TokenSource, Written};
use crate::onboarding::CliError;
use crate::open;
use crate::own_server::proven_url;
use crate::save_changes::{Server, save_changes};
use crate::tui::{
    self, BODY, Editor, Frame, Ink, Key, Line, Screen, Size, Waited, clip, inline_bold,
    inline_good, inline_quiet, inline_warn, mark, mask_all, mask_none, pad, wrap,
};

const EXPIRY_WINDOW_DAYS: u64 = 7;
const MAX_PORT_SEARCH: u16 = 20;
const LABEL_COL: usize = 13;

#[derive(Args, Debug, Clone, Default)]
pub(crate) struct SetupOptions {
    /// Loopback TCP port for local tapekeepd (default: previous port or 7620)
    #[arg(long)]
    pub port: Option<u16>,
    /// SQLite WAL database path (default: <state_dir>/local-archive.db)
    #[arg(long)]
    pub db: Option<PathBuf>,
    /// Explicit path to tapekeepd binary (defaults to sibling of tapekeep or PATH)
    #[arg(long)]
    pub tapekeepd: Option<PathBuf>,
    /// Local dashboard login handle for a new archive
    #[arg(long)]
    pub handle: Option<String>,
    /// Connect to a shared team server instead of a local archive
    #[arg(long)]
    pub server_url: Option<String>,
    /// Scoped read/export/MCP token (tk_rd_...) for team server mode
    #[arg(long)]
    pub read_token: Option<String>,
    /// Import existing sessions once without starting background recording
    #[arg(long)]
    pub once: bool,
    /// Do not offer or launch the browser automatically
    #[arg(long)]
    pub no_open: bool,
    /// Run headlessly with defaults and flags without opening the interactive screen
    #[arg(long)]
    pub non_interactive: bool,
    /// Connect one or more MCP clients (repeatable: claude-code, codex, cursor, opencode, gemini-cli, antigravity)
    #[arg(long = "connect-client")]
    pub connect_client: Vec<String>,
    /// Explicit workspace root(s) to scan for repo-local session logs
    #[arg(long)]
    pub workspace: Vec<PathBuf>,
    /// Poll interval in seconds for background recording
    #[arg(long, default_value_t = crate::EVERY_SECS)]
    pub interval_secs: u64,
    /// Hidden: set by install.sh / install.ps1 to show the installed badge in the header
    #[arg(long, hide = true)]
    pub installed_version: Option<String>,
    /// Hidden: set by install.sh when the install directory is not on PATH in this shell
    #[arg(long, hide = true)]
    pub path_hint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveMode {
    Local,
    Team,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PasswordMode {
    AutoGenerate,
    Custom(String),
}

#[derive(Debug, Clone)]
struct ClientProbe {
    client: McpClient,
    display_path: String,
    detected: bool,
    already_connected: bool,
}

#[derive(Debug, Clone)]
struct Survey {
    existing_cfg: crate::ClientConfig,
    db_path: PathBuf,
    db_exists: bool,
    home: PathBuf,
    default_handle: String,
    total_logs: usize,
    tools: Vec<(&'static str, usize)>,
    expiring_claude: usize,
    extra_claude_folders: Vec<PathBuf>,
    suggested_port: u16,
    port_note: Option<String>,
    clients: Vec<ClientProbe>,
}

#[derive(Debug, Clone)]
struct Plan {
    mode: ArchiveMode,
    // Local mode
    port: u16,
    port_note: Option<String>,
    db_path: PathBuf,
    db_exists: bool,
    handle: String,
    password: PasswordMode,
    // Team mode
    team_url: String,
    team_ingest_token: String,
    team_read_token: String,
    team_status_note: Option<String>,
    // Shared capture & background settings
    capture_all_repos: bool,
    allowed_repos: Vec<String>,
    include_claude_folders: BTreeSet<PathBuf>,
    background: bool,
}

impl Plan {
    fn from_survey(
        survey: &Survey,
        opts: &SetupOptions,
        cli_url: Option<&str>,
        cli_token: Option<&str>,
    ) -> Self {
        let saved_team_url = survey
            .existing_cfg
            .server_url
            .as_deref()
            .filter(|u| !is_loopback_url(u))
            .map(str::to_string);
        let explicit_team = opts
            .server_url
            .as_deref()
            .or(cli_url)
            .filter(|u| !u.trim().is_empty())
            .map(|u| u.trim().to_string());
        let mode = if explicit_team.is_some()
            || (saved_team_url.is_some() && !survey.db_exists && opts.port.is_none())
        {
            ArchiveMode::Team
        } else {
            ArchiveMode::Local
        };
        let team_url = explicit_team.or(saved_team_url).unwrap_or_default();
        let team_ingest_token = cli_token
            .map(str::to_string)
            .or_else(|| {
                (mode == ArchiveMode::Team)
                    .then(|| survey.existing_cfg.token.clone())
                    .flatten()
            })
            .unwrap_or_default();
        let team_read_token = opts
            .read_token
            .clone()
            .or_else(|| {
                (mode == ArchiveMode::Team)
                    .then(|| survey.existing_cfg.read_token.clone())
                    .flatten()
            })
            .unwrap_or_default();

        let handle = opts
            .handle
            .as_deref()
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| is_valid_handle(h) && !h.starts_with('-'))
            .unwrap_or_else(|| survey.default_handle.clone());

        let capture_all_repos = if survey.existing_cfg.server_url.is_some() {
            survey.existing_cfg.capture_all_repos
        } else {
            true
        };

        Self {
            mode,
            port: survey.suggested_port,
            port_note: survey.port_note.clone(),
            db_path: survey.db_path.clone(),
            db_exists: survey.db_exists,
            handle,
            password: PasswordMode::AutoGenerate,
            team_url,
            team_ingest_token,
            team_read_token,
            team_status_note: None,
            capture_all_repos,
            allowed_repos: survey.existing_cfg.allowed_repos.clone(),
            include_claude_folders: BTreeSet::new(),
            background: !opts.once,
        }
    }

    fn is_changed_from(&self, initial: &Self) -> bool {
        self.mode != initial.mode
            || self.port != initial.port
            || self.handle != initial.handle
            || self.password != initial.password
            || self.team_url != initial.team_url
            || self.team_ingest_token != initial.team_ingest_token
            || self.team_read_token != initial.team_read_token
            || self.capture_all_repos != initial.capture_all_repos
            || self.allowed_repos != initial.allowed_repos
            || self.include_claude_folders != initial.include_claude_folders
            || self.background != initial.background
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepState {
    Pending,
    Active,
    Done,
    Failed,
}

#[derive(Debug, Clone)]
struct ApplyStep {
    label: &'static str,
    state: StepState,
    detail: String,
}

#[derive(Debug, Clone)]
struct ApplyProgress {
    heading: String,
    steps: [ApplyStep; 3],
}

impl ApplyProgress {
    fn new(mode: ArchiveMode, background: bool) -> Self {
        let (heading, first_label, third_label) = match mode {
            ArchiveMode::Local => (
                "Setting up your local Tapekeep archive".into(),
                "Archive & server",
                if background {
                    "Background watch"
                } else {
                    "One-time import"
                },
            ),
            ArchiveMode::Team => (
                "Connecting to your team Tapekeep server".into(),
                "Team server",
                if background {
                    "Background watch"
                } else {
                    "One-time sync"
                },
            ),
        };
        Self {
            heading,
            steps: [
                ApplyStep {
                    label: first_label,
                    state: StepState::Active,
                    detail: "Preparing…".into(),
                },
                ApplyStep {
                    label: "Import & redact",
                    state: StepState::Pending,
                    detail: "Waiting…".into(),
                },
                ApplyStep {
                    label: third_label,
                    state: StepState::Pending,
                    detail: "Waiting…".into(),
                },
            ],
        }
    }

    fn set(&mut self, index: usize, state: StepState, detail: impl Into<String>) {
        if let Some(step) = self.steps.get_mut(index) {
            step.state = state;
            step.detail = detail.into();
        }
    }
}

#[derive(Debug, Clone)]
struct Applied {
    mode: ArchiveMode,
    url: String,
    console_url: String,
    db_path: Option<PathBuf>,
    read_token_saved: bool,
    recorder: Recorder,
    is_once: bool,
    stops_at_logout: bool,
    facts: FactsSnapshot,
    own_password_handle: Option<String>,
    generated_sign_in: Option<crate::GeneratedSignIn>,
    team_actor: Option<String>,
    search_suggestion: Option<String>,
    warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct ConnectOutcome {
    connected: Vec<McpClient>,
    already: Vec<McpClient>,
    failed: Vec<(McpClient, String)>,
    opened_browser: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewField {
    Archive,
    SignIn,
    Capture,
    Address,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlowAction {
    Continue,
    Back,
    Quit,
}

pub(crate) struct SetupContext<'a> {
    pub opts: SetupOptions,
    pub cli_url: Option<String>,
    pub cli_token: Option<String>,
    pub cli_harness_dirs: &'a BTreeMap<String, Vec<PathBuf>>,
    pub json_mode: bool,
    pub config_dir: &'a Path,
    pub state_dir: &'a Path,
}

pub(crate) async fn run(ctx: SetupContext<'_>) -> Result<(), CliError> {
    let connect_clients = parse_connect_clients(&ctx.opts.connect_client)?;
    let has_headless_flags = ctx.opts.non_interactive
        || ctx.json_mode
        || ctx.opts.server_url.is_some()
        || ctx.cli_url.is_some()
        || ctx.cli_token.is_some()
        || ctx.opts.read_token.is_some()
        || !connect_clients.is_empty();

    // On Windows or non-UTF-8/dumb terminals when called interactively without headless flags,
    // delegate cleanly to the existing cross-platform guided `tapekeep up` flow.
    if !has_headless_flags && !tui::has_screen() {
        return delegate_to_up(&ctx).await;
    }

    if has_headless_flags || !tui::has_screen() {
        return run_headless(&ctx, &connect_clients).await;
    }

    run_interactive(&ctx).await
}

fn parse_connect_clients(raw: &[String]) -> Result<Vec<McpClient>, CliError> {
    let mut out = Vec::new();
    for name in raw {
        let client = McpClient::parse(name)?;
        if !out.contains(&client) {
            out.push(client);
        }
    }
    Ok(out)
}

async fn delegate_to_up(ctx: &SetupContext<'_>) -> Result<(), CliError> {
    let cmd = crate::Command::Up {
        port: ctx.opts.port,
        db: ctx.opts.db.clone(),
        tapekeepd: ctx.opts.tapekeepd.clone(),
        handle: ctx.opts.handle.clone(),
        workspace: ctx.opts.workspace.clone(),
        interval_secs: ctx.opts.interval_secs,
        once: ctx.opts.once,
        no_open: ctx.opts.no_open,
        leave_team: false,
    };
    crate::run_legacy_commands(
        cmd,
        ctx.cli_url.clone(),
        ctx.cli_token.clone(),
        ctx.cli_harness_dirs,
        ctx.json_mode,
        ctx.config_dir,
        ctx.state_dir,
    )
    .await
    .map_err(|e| e.downcast().unwrap_or_else(crate::map_anyhow_error))
}

async fn run_headless(
    ctx: &SetupContext<'_>,
    connect_clients: &[McpClient],
) -> Result<(), CliError> {
    if ctx.json_mode {
        first_run::keep_stdout_for_json();
    }
    let survey = survey_machine(ctx).await?;
    let plan = Plan::from_survey(
        &survey,
        &ctx.opts,
        ctx.cli_url.as_deref(),
        ctx.cli_token.as_deref(),
    );
    let progress = Arc::new(Mutex::new(ApplyProgress::new(plan.mode, plan.background)));
    let facts = Arc::new(Mutex::new(Facts::default()));
    let applied = apply_plan(ctx, &plan, Arc::clone(&progress), Arc::clone(&facts)).await?;
    let outcome = connect_selected_clients(ctx, &applied, &survey.home, connect_clients, false);
    if ctx.json_mode {
        let payload = serde_json::json!({
            "completed": true,
            "mode": match applied.mode { ArchiveMode::Local => "local", ArchiveMode::Team => "team" },
            "url": applied.url,
            "console": applied.console_url,
            "database": applied.db_path,
            "recording_in_background": applied.recorder.is_in_background(),
            "watcher_pid": applied.recorder.pid(),
            "sessions_imported": applied.facts.sessions,
            "secrets_masked": applied.facts.secrets,
            "cache_saved_usd": applied.facts.cache_saved_usd,
            "connected_clients": outcome.connected.iter().map(|c| c.display_name()).collect::<Vec<_>>(),
            "already_connected_clients": outcome.already.iter().map(|c| c.display_name()).collect::<Vec<_>>(),
            "failed_clients": outcome.failed.iter().map(|(c, err)| serde_json::json!({ "client": c.display_name(), "error": err })).collect::<Vec<_>>(),
            "sign_in": applied.generated_sign_in.as_ref().map(|g| serde_json::json!({
                "handle": g.handle,
                "password": g.password,
                "reset_command": g.reset_command,
            })),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
    } else {
        print_summary(
            &applied,
            &outcome,
            ctx.opts.path_hint.as_deref(),
            &survey.home,
        );
    }
    Ok(())
}

async fn run_interactive(ctx: &SetupContext<'_>) -> Result<(), CliError> {
    let badge: &'static str = if ctx.opts.installed_version.is_some() {
        "installed, signature verified"
    } else {
        ""
    };
    let mut screen = Screen::enter().map_err(|e| {
        CliError::new(
            E_INTERNAL,
            format!("could not open interactive setup screen: {e}"),
            "Run `tapekeep up` or `tapekeep setup --non-interactive` instead.",
        )
    })?;
    let _silence = SilenceGuard::enter();

    // Phase 1: fast concurrent survey of harnesses, folders, ports, and MCP clients.
    let survey = match screen
        .wait(
            |size, spin| view_survey(size, badge, spin),
            survey_machine(ctx),
        )
        .await
    {
        Waited::Done(Ok(survey)) => survey,
        Waited::Done(Err(err)) => {
            drop(_silence);
            drop(screen);
            return Err(err);
        }
        Waited::Back | Waited::Quit => {
            drop(_silence);
            drop(screen);
            return Err(CliError::stopped("Setup cancelled. Nothing was changed."));
        }
    };

    let initial_plan = Plan::from_survey(
        &survey,
        &ctx.opts,
        ctx.cli_url.as_deref(),
        ctx.cli_token.as_deref(),
    );
    let mut plan = initial_plan.clone();
    let mut applied: Option<Applied> = None;
    let mut preserved_generated: Option<crate::GeneratedSignIn> = None;
    let mut preserved_own_handle: Option<String> = None;
    let mut clients = survey.clients.clone();
    let mut review_cursor: usize = 0;

    enum Stage {
        Review,
        Apply,
        Connect,
    }

    let mut stage = Stage::Review;
    let mut final_outcome: Option<ConnectOutcome> = None;

    loop {
        match stage {
            Stage::Review => {
                let rows = review_fields(&plan);
                let max_index = rows.len();
                review_cursor = review_cursor.min(max_index);
                let is_existing = survey.existing_cfg.server_url.is_some() || survey.db_exists;
                let changed = plan.is_changed_from(&initial_plan);
                let key = screen
                    .key(|size| {
                        view_review(
                            size,
                            badge,
                            &survey,
                            &plan,
                            &rows,
                            review_cursor,
                            is_existing,
                            changed,
                        )
                    })
                    .await;
                match key {
                    Key::Up | Key::Char('k') => {
                        review_cursor = review_cursor.saturating_sub(1);
                    }
                    Key::Down | Key::Char('j') => {
                        review_cursor = (review_cursor + 1).min(max_index);
                    }
                    Key::Home => {
                        review_cursor = 0;
                    }
                    Key::End => {
                        review_cursor = max_index;
                    }
                    Key::Enter => {
                        if review_cursor == 0 {
                            if let Some(problem) = plan_problem(&plan) {
                                plan.team_status_note = Some(problem);
                                continue;
                            }
                            stage = Stage::Apply;
                        } else if let Some(&field) = rows.get(review_cursor - 1) {
                            let action = match field {
                                ReviewField::Archive => {
                                    edit_archive(&mut screen, &mut plan, &survey, badge).await
                                }
                                ReviewField::SignIn => {
                                    edit_sign_in(&mut screen, &mut plan, &survey, badge).await
                                }
                                ReviewField::Capture => {
                                    edit_capture(&mut screen, &mut plan, &survey, badge).await
                                }
                                ReviewField::Address => {
                                    edit_address(&mut screen, &mut plan, ctx, badge).await
                                }
                                ReviewField::Background => {
                                    edit_background(&mut screen, &mut plan, badge).await
                                }
                            };
                            if action == FlowAction::Quit {
                                break;
                            }
                        }
                    }
                    Key::Esc => {
                        if applied.is_some() {
                            stage = Stage::Connect;
                        } else {
                            break;
                        }
                    }
                    Key::Quit => break,
                    _ => {}
                }
            }

            Stage::Apply => {
                let progress = Arc::new(Mutex::new(ApplyProgress::new(plan.mode, plan.background)));
                let facts = Arc::new(Mutex::new(Facts::default()));
                let progress_view = Arc::clone(&progress);
                let facts_view = Arc::clone(&facts);
                let result = screen
                    .wait(
                        |size, spin| view_apply(size, badge, spin, &progress_view, &facts_view),
                        apply_plan(ctx, &plan, Arc::clone(&progress), Arc::clone(&facts)),
                    )
                    .await;
                match result {
                    Waited::Done(Ok(mut done)) => {
                        if let Some(generated) = done.generated_sign_in.clone() {
                            preserved_generated = Some(generated);
                        } else if done.generated_sign_in.is_none() {
                            done.generated_sign_in = preserved_generated.clone();
                        }
                        if let Some(h) = done.own_password_handle.clone() {
                            preserved_own_handle = Some(h);
                        } else if done.own_password_handle.is_none() {
                            done.own_password_handle = preserved_own_handle.clone();
                        }
                        if done.mode == ArchiveMode::Local {
                            plan.db_exists = true;
                        }
                        applied = Some(done);
                        clients = detect_mcp_clients(&survey.home);
                        stage = Stage::Connect;
                    }
                    Waited::Done(Err(err)) => {
                        let decision = show_apply_error(&mut screen, badge, &err).await;
                        match decision {
                            FlowAction::Continue => stage = Stage::Apply,
                            FlowAction::Back => stage = Stage::Review,
                            FlowAction::Quit => break,
                        }
                    }
                    Waited::Back => stage = Stage::Review,
                    Waited::Quit => break,
                }
            }

            Stage::Connect => {
                let Some(done) = applied.as_ref() else {
                    stage = Stage::Review;
                    continue;
                };
                match run_connect_screen(&mut screen, badge, done, &mut clients, ctx, &survey.home)
                    .await
                {
                    ConnectDecision::Finished(outcome) => {
                        final_outcome = Some(outcome);
                        break;
                    }
                    ConnectDecision::Back => {
                        stage = Stage::Review;
                    }
                    ConnectDecision::Quit => break,
                }
            }
        }
    }

    drop(_silence);
    drop(screen);

    if let (Some(done), Some(outcome)) = (applied.as_ref(), final_outcome.as_ref()) {
        print_summary(done, outcome, ctx.opts.path_hint.as_deref(), &survey.home);
        return Ok(());
    }

    // If the user quit after Apply already created an archive, still show the URL and any
    // one-time generated password so credentials are never lost.
    if let Some(done) = applied.as_ref() {
        let empty = ConnectOutcome {
            connected: Vec::new(),
            already: Vec::new(),
            failed: Vec::new(),
            opened_browser: false,
        };
        print_summary(done, &empty, ctx.opts.path_hint.as_deref(), &survey.home);
        return Ok(());
    }

    // If the user cancelled before applying, exit cleanly (0) with a clear path back.
    println!();
    println!("  Setup cancelled. Nothing was changed.");
    println!("    Set up later  tapekeep setup");
    if let Some(dir) = ctx.opts.path_hint.as_deref().filter(|d| !d.is_empty()) {
        println!("    This window   export PATH=\"{dir}:$PATH\"");
    }
    println!();
    Ok(())
}

// Survey ----------------------------------------------------------------------

async fn survey_machine(ctx: &SetupContext<'_>) -> Result<Survey, CliError> {
    let existing_cfg = crate::load_config(ctx.config_dir).map_err(crate::map_anyhow_error)?;
    let db_path_raw = ctx
        .opts
        .db
        .clone()
        .unwrap_or_else(|| ctx.state_dir.join("local-archive.db"));
    let db_path = std::path::absolute(&db_path_raw).map_err(crate::map_anyhow_error)?;
    let db_exists = db_path.exists();
    let home = crate::home_dir();
    let default_handle = crate::handle_from_user_name(&crate::system_user_name());

    let ignore = crate::load_global_traceignore(ctx.config_dir).map_err(crate::map_anyhow_error)?;
    let cfg_clone = existing_cfg.clone();
    let workspace = ctx.opts.workspace.clone();
    let cli_dirs = ctx.cli_harness_dirs.clone();
    let home_clone = home.clone();

    let scan_task = tokio::task::spawn_blocking(move || {
        let discovery = crate::build_discovery_config(
            &cfg_clone.workspace_roots,
            &workspace,
            &cfg_clone.harness_dirs,
            &cli_dirs,
        );
        let sources = logs_to_read(&discovery, &ignore);
        let total_logs = sources.len();
        let mut by_tool: BTreeMap<&'static str, usize> = BTreeMap::new();
        let expiry = Expiry {
            now_secs: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            within_days: EXPIRY_WINDOW_DAYS,
            retention_days: None,
        };
        let mut expiring_claude = 0usize;
        for src in &sources {
            let short = harness_display_name(src.harness)
                .split(" (")
                .next()
                .unwrap_or(harness_display_name(src.harness));
            *by_tool.entry(short).or_default() += 1;
            if src.harness == HarnessKind::ClaudeCode && expiry.is_near(src) == Some(true) {
                expiring_claude += 1;
            }
        }
        let mut tools: Vec<(&'static str, usize)> = by_tool.into_iter().collect();
        tools.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let extra_claude_folders = crate::claude_folders_not_read(&cfg_clone, &cli_dirs);
        let clients = detect_mcp_clients(&home_clone);
        (
            total_logs,
            tools,
            expiring_claude,
            extra_claude_folders,
            clients,
        )
    });

    let http = crate::build_pinned_client().map_err(crate::map_anyhow_error)?;
    let saved_url = existing_cfg.url_of_archive(&db_path).map(str::to_string);
    let places = Places {
        config_dir: ctx.config_dir,
        db_path: &db_path,
        saved_url: saved_url.as_deref(),
        command: UP,
    };
    let preferred_port = match ctx.opts.port {
        Some(p) => p,
        None => places.known_port(&http).await.unwrap_or(DEFAULT_PORT),
    };
    let (suggested_port, port_note) = pick_port(&http, &places, preferred_port).await;

    let (total_logs, tools, expiring_claude, extra_claude_folders, clients) = scan_task
        .await
        .map_err(|e| CliError::new(E_INTERNAL, format!("survey failed: {e}"), "Try again."))?;

    Ok(Survey {
        existing_cfg,
        db_path,
        db_exists,
        home,
        default_handle,
        total_logs,
        tools,
        expiring_claude,
        extra_claude_folders,
        suggested_port,
        port_note,
        clients,
    })
}

async fn pick_port(
    http: &crate::Client,
    places: &Places<'_>,
    preferred: u16,
) -> (u16, Option<String>) {
    if is_port_free(preferred) {
        return (preferred, Some("free".into()));
    }
    if places
        .running(http)
        .await
        .is_some_and(|own| own.is_on(preferred))
    {
        return (preferred, Some("running Tapekeep".into()));
    }
    if places.refuse_stranger(http, preferred).await.is_ok() {
        return (preferred, Some("Tapekeep".into()));
    }
    for offset in 1..=MAX_PORT_SEARCH {
        if let Some(candidate) = preferred.checked_add(offset)
            && is_port_free(candidate)
        {
            return (
                candidate,
                Some(format!("{preferred} busy, picked {candidate}")),
            );
        }
    }
    (preferred, Some("port busy — pick another".into()))
}

fn is_port_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

fn detect_mcp_clients(home: &Path) -> Vec<ClientProbe> {
    CLIENTS
        .into_iter()
        .map(|client| {
            let config_path = client.config_path(home, |k| std::env::var_os(k));
            let already_connected = fs::read_to_string(&config_path).ok().is_some_and(|raw| {
                mcp_config::without_entry(client, &raw, mcp_config::names_tapekeep)
                    .ok()
                    .flatten()
                    .is_some()
            });
            let detected = already_connected
                || config_path.exists()
                || client_marker_exists(client, home)
                || client_binary_on_path(client);
            ClientProbe {
                client,
                display_path: in_home(&config_path, home),
                detected,
                already_connected,
            }
        })
        .collect()
}

fn client_marker_exists(client: McpClient, home: &Path) -> bool {
    match client {
        McpClient::ClaudeCode => {
            home.join(".claude").is_dir() || home.join(".claude.json").exists()
        }
        McpClient::Codex => home.join(".codex").is_dir(),
        McpClient::Cursor => home.join(".cursor").is_dir(),
        McpClient::OpenCode => home.join(".config/opencode").is_dir(),
        McpClient::GeminiCli => home.join(".gemini").is_dir(),
        McpClient::Antigravity => {
            home.join(".gemini/antigravity").is_dir() || home.join(".gemini/config").is_dir()
        }
    }
}

fn client_binary_on_path(client: McpClient) -> bool {
    let bin = match client {
        McpClient::ClaudeCode => "claude",
        McpClient::Codex => "codex",
        McpClient::Cursor => "cursor",
        McpClient::OpenCode => "opencode",
        McpClient::GeminiCli => "gemini",
        McpClient::Antigravity => "antigravity",
    };
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file())
}

// Review screen (Step 1 of 2) -------------------------------------------------

fn review_fields(plan: &Plan) -> Vec<ReviewField> {
    match plan.mode {
        ArchiveMode::Local => vec![
            ReviewField::Archive,
            ReviewField::SignIn,
            ReviewField::Capture,
            ReviewField::Address,
            ReviewField::Background,
        ],
        ArchiveMode::Team => vec![
            ReviewField::Archive,
            ReviewField::SignIn,
            ReviewField::Capture,
            ReviewField::Background,
        ],
    }
}

fn plan_problem(plan: &Plan) -> Option<String> {
    if plan.mode == ArchiveMode::Team {
        if plan.team_url.trim().is_empty() {
            return Some("Select Archive to enter your team server URL.".into());
        }
        if plan.team_ingest_token.trim().is_empty() {
            return Some("Select Tokens to enter your ingest token (tk_ing_...).".into());
        }
    }
    if !plan.capture_all_repos && plan.allowed_repos.is_empty() {
        return Some("Select Capture to add at least one repo or switch to All repos.".into());
    }
    None
}

fn view_survey(_size: Size, badge: &'static str, spin: char) -> Frame {
    Frame {
        badge,
        place: "Set up",
        body: vec![
            Line::new(),
            Line::new()
                .accent(format!("  {spin} "))
                .bold("Looking for AI coding sessions, tools, and open ports"),
            Line::new(),
            Line::new().dim("    Everything stays on this computer. Nothing is uploaded."),
        ],
        footer: "Esc cancel  ·  Ctrl+C quit",
        cursor: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn view_review(
    size: Size,
    badge: &'static str,
    survey: &Survey,
    plan: &Plan,
    fields: &[ReviewField],
    cursor: usize,
    is_existing: bool,
    changed: bool,
) -> Frame {
    let inner = size.inner();
    let val_cols = inner.saturating_sub(LABEL_COL + 2);
    let mut body = Vec::with_capacity(BODY);

    body.push(Line::new());
    if is_existing {
        body.push(Line::new().bold("  Tapekeep is already set up here."));
        body.push(Line::new().dim("  Press Enter to continue, or select any row below to edit."));
    } else if survey.expiring_claude > 0 {
        body.push(
            Line::new().bold("  Ready to archive your AI coding sessions with sensible defaults."),
        );
        body.push(Line::new().add(Ink::Warn, "  ! ").plain(format!(
            "{} Claude Code {} expire within {EXPIRY_WINDOW_DAYS} days — Enter keeps them.",
            number(survey.expiring_claude),
            if survey.expiring_claude == 1 {
                "log"
            } else {
                "logs"
            },
        )));
    } else {
        body.push(
            Line::new().bold("  Ready to archive your AI coding sessions with sensible defaults."),
        );
        body.push(
            Line::new().dim("  Press Enter to start, or select any setting below to change it."),
        );
    }
    body.push(Line::new());

    let primary = if is_existing && changed {
        "Save changes and apply"
    } else if is_existing {
        "Keep current settings"
    } else {
        "Continue with these settings"
    };
    body.push(mark(cursor == 0).add(if cursor == 0 { Ink::Bold } else { Ink::Plain }, primary));
    body.push(Line::new());

    for (idx, field) in fields.iter().enumerate() {
        let selected = cursor == idx + 1;
        let (label, summary, ink) = describe_field(*field, plan, survey);
        body.push(
            mark(selected)
                .add(
                    if selected { Ink::Bold } else { Ink::Dim },
                    pad(label, LABEL_COL),
                )
                .add(
                    if selected { Ink::Bold } else { ink },
                    clip(&summary, val_cols),
                ),
        );
    }

    if let Some(note) = &plan.team_status_note {
        if body.len() + 2 <= BODY {
            body.push(Line::new());
        }
        if body.len() < BODY {
            body.push(Line::new().add(
                Ink::Warn,
                format!("  ! {}", clip(note, inner.saturating_sub(4))),
            ));
        }
    } else if body.len() < BODY {
        let hint = review_row_hint(cursor, fields, plan);
        body.push(Line::new().dim(format!("  {}", clip(hint, inner.saturating_sub(2)))));
    }

    Frame {
        badge,
        place: "Set up · 1 of 2",
        body,
        footer: "↑↓ move   ↵ select   Esc quit",
        cursor: None,
    }
}

fn review_row_hint(cursor: usize, fields: &[ReviewField], plan: &Plan) -> &'static str {
    if cursor == 0 {
        return "Press Enter to accept, or use arrows to edit any row.";
    }
    match fields.get(cursor - 1) {
        Some(ReviewField::Archive) => {
            "Switch between a private local SQLite archive and a team server."
        }
        Some(ReviewField::SignIn) if plan.mode == ArchiveMode::Team => {
            "Set your team ingest token and optional read token (hidden while typing)."
        }
        Some(ReviewField::SignIn) => "Choose your local dashboard username and password.",
        Some(ReviewField::Capture) => {
            "Pick all repos or an allowlist, and include extra Claude folders."
        }
        Some(ReviewField::Address) => "Change the loopback port (127.0.0.1 only, never public).",
        Some(ReviewField::Background) => {
            "Keep recording new sessions automatically, or import once."
        }
        None => "Press Enter to continue.",
    }
}

fn describe_field(field: ReviewField, plan: &Plan, survey: &Survey) -> (&'static str, String, Ink) {
    match field {
        ReviewField::Archive => match plan.mode {
            ArchiveMode::Local => {
                let detail = if survey.total_logs == 0 {
                    "Local SQLite · ready for your first session".into()
                } else {
                    let top: Vec<&str> =
                        survey.tools.iter().take(3).map(|(name, _)| *name).collect();
                    let extra = survey.tools.len().saturating_sub(top.len());
                    let tools_str = if extra > 0 {
                        format!("{} +{extra}", top.join(", "))
                    } else {
                        top.join(", ")
                    };
                    format!(
                        "Local SQLite · {} {} ({tools_str})",
                        number(survey.total_logs),
                        if survey.total_logs == 1 {
                            "log"
                        } else {
                            "logs"
                        }
                    )
                };
                ("Archive", detail, Ink::Plain)
            }
            ArchiveMode::Team => {
                let url = if plan.team_url.is_empty() {
                    "Team server (enter URL)".into()
                } else {
                    format!("Team server · {}", plan.team_url)
                };
                ("Archive", url, Ink::Plain)
            }
        },
        ReviewField::SignIn => match plan.mode {
            ArchiveMode::Local => {
                if plan.db_exists {
                    (
                        "Sign-in",
                        "Existing dashboard account (kept)".into(),
                        Ink::Plain,
                    )
                } else {
                    let pw = match &plan.password {
                        PasswordMode::AutoGenerate => "auto-generate strong password",
                        PasswordMode::Custom(_) => "custom password set",
                    };
                    ("Sign-in", format!("{} · {pw}", plan.handle), Ink::Plain)
                }
            }
            ArchiveMode::Team => {
                let ing = if plan.team_ingest_token.is_empty() {
                    "ingest missing"
                } else {
                    "ingest ✓"
                };
                let rd = if plan.team_read_token.is_empty() {
                    "read none"
                } else {
                    "read ✓"
                };
                let ink = if plan.team_ingest_token.is_empty() {
                    Ink::Warn
                } else {
                    Ink::Plain
                };
                ("Tokens", format!("{ing} · {rd}"), ink)
            }
        },
        ReviewField::Capture => {
            let base = if plan.capture_all_repos {
                "All repos".to_string()
            } else if plan.allowed_repos.is_empty() {
                "Specific repos (none added yet)".to_string()
            } else {
                format!(
                    "{} allowed {}",
                    plan.allowed_repos.len(),
                    if plan.allowed_repos.len() == 1 {
                        "repo"
                    } else {
                        "repos"
                    }
                )
            };
            let extra = if !plan.include_claude_folders.is_empty() {
                let n = plan.include_claude_folders.len();
                format!(
                    " · +{n} extra Claude {}",
                    if n == 1 { "folder" } else { "folders" }
                )
            } else if !survey.extra_claude_folders.is_empty() {
                let n = survey.extra_claude_folders.len();
                format!(
                    " · {n} extra Claude {} found",
                    if n == 1 { "folder" } else { "folders" }
                )
            } else {
                String::new()
            };
            ("Capture", format!("{base}{extra}"), Ink::Plain)
        }
        ReviewField::Address => {
            let note = plan
                .port_note
                .as_deref()
                .map(|n| format!("  ({n})"))
                .unwrap_or_default();
            (
                "Address",
                format!("http://127.0.0.1:{}{note}", plan.port),
                Ink::Plain,
            )
        }
        ReviewField::Background => (
            "Background",
            if plan.background {
                "Record automatically in the background".into()
            } else {
                "One-time import only (no background watcher)".into()
            },
            Ink::Plain,
        ),
    }
}

// Edit sub-screens ------------------------------------------------------------

async fn edit_archive(
    screen: &mut Screen,
    plan: &mut Plan,
    survey: &Survey,
    badge: &'static str,
) -> FlowAction {
    let mut cursor = usize::from(plan.mode == ArchiveMode::Team);
    loop {
        let db_display = in_home(&survey.db_path, &survey.home);
        let key = screen
            .key(|size| {
                let inner = size.inner();
                Frame {
                    badge,
                    place: "Set up · Archive",
                    body: vec![
                        Line::new(),
                        Line::new().bold("  Where should Tapekeep store your sessions?"),
                        Line::new(),
                        mark(cursor == 0).add(
                            if cursor == 0 { Ink::Bold } else { Ink::Plain },
                            "Local archive on this computer (recommended)",
                        ),
                        Line::new().dim(format!(
                            "    {}",
                            clip(
                                &format!("Private SQLite WAL database at {db_display}"),
                                inner
                            )
                        )),
                        Line::new(),
                        mark(cursor == 1).add(
                            if cursor == 1 { Ink::Bold } else { Ink::Plain },
                            "Shared team server",
                        ),
                        Line::new().dim(format!(
                            "    {}",
                            clip(
                                "Upload client-redacted traces to an existing tapekeepd over HTTPS",
                                inner
                            )
                        )),
                    ],
                    footer: "↑↓ move   ↵ select   Esc back",
                    cursor: None,
                }
            })
            .await;
        match key {
            Key::Up | Key::Char('k') | Key::Home => cursor = cursor.saturating_sub(1),
            Key::Down | Key::Char('j') | Key::End => cursor = (cursor + 1).min(1),
            Key::Esc => return FlowAction::Back,
            Key::Quit => return FlowAction::Quit,
            Key::Enter => {
                if cursor == 0 {
                    plan.mode = ArchiveMode::Local;
                    plan.team_status_note = None;
                    return FlowAction::Continue;
                }
                plan.mode = ArchiveMode::Team;
                return edit_team_server(screen, plan, badge).await;
            }
            _ => {}
        }
    }
}

async fn edit_team_server(screen: &mut Screen, plan: &mut Plan, badge: &'static str) -> FlowAction {
    // 1) Server URL + live reachability check
    let mut url_editor = Editor::new(&plan.team_url);
    let mut err_msg: Option<String> = None;
    loop {
        let key = screen
            .key(|size| {
                let input_cols = size.inner().saturating_sub(4);
                let (shown, col) = url_editor.view(input_cols, mask_none);
                let mut body = vec![
                    Line::new(),
                    Line::new().bold("  Shared team server URL"),
                    Line::new()
                        .dim("  HTTPS is required off loopback (e.g. https://traces.example.com)."),
                    Line::new(),
                    Line::new().accent("  ▸ ").plain(&shown),
                    Line::new(),
                ];
                if let Some(msg) = &err_msg {
                    for line in wrap(msg, size.inner().saturating_sub(4), 3) {
                        body.push(Line::new().add(Ink::Warn, format!("  ! {line}")));
                    }
                }
                Frame {
                    badge,
                    place: "Set up · Team server",
                    body,
                    footer: "Enter verify & next  ·  Esc back  ·  Ctrl+C quit",
                    cursor: Some((4, 4 + col)),
                }
            })
            .await;
        match key {
            Key::Quit => return FlowAction::Quit,
            Key::Esc => return FlowAction::Back,
            Key::Enter => {
                let raw = url_editor.value().trim().to_string();
                let valid = match crate::validate_server_url(&raw) {
                    Ok(u) => u.as_str().trim_end_matches('/').to_string(),
                    Err(e) => {
                        err_msg = Some(e.to_string());
                        continue;
                    }
                };
                // Quick live probe against /readyz
                let probe_url = valid.clone();
                let probed = screen
                    .wait(
                        |_, spin| Frame {
                            badge,
                            place: "Set up · Team server",
                            body: vec![
                                Line::new(),
                                Line::new()
                                    .accent(format!("  {spin} "))
                                    .bold(format!("Checking {probe_url}/readyz")),
                            ],
                            footer: "Esc cancel  ·  Ctrl+C quit",
                            cursor: None,
                        },
                        probe_team_readyz(&valid),
                    )
                    .await;
                match probed {
                    Waited::Quit => return FlowAction::Quit,
                    Waited::Back => continue,
                    Waited::Done(Ok(())) => {
                        plan.team_url = valid;
                        plan.team_status_note = None;
                        break;
                    }
                    Waited::Done(Err(msg)) => {
                        err_msg = Some(msg);
                    }
                }
            }
            other => {
                if url_editor.press(other) {
                    err_msg = None;
                }
            }
        }
    }

    edit_team_tokens(screen, plan, badge).await
}

async fn probe_team_readyz(base_url: &str) -> Result<(), String> {
    let http = crate::build_pinned_client().map_err(|e| e.to_string())?;
    let resp = http
        .get(format!("{base_url}/readyz"))
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .timeout(std::time::Duration::from_secs(6))
        .send()
        .await
        .map_err(|e| format!("Could not reach {base_url}/readyz: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "{base_url}/readyz answered HTTP {}",
            resp.status().as_u16()
        ));
    }
    Ok(())
}

async fn edit_team_tokens(screen: &mut Screen, plan: &mut Plan, badge: &'static str) -> FlowAction {
    // Step A: Ingest token (masked)
    let mut ing = Editor::new(&plan.team_ingest_token);
    let mut err_msg: Option<String> = None;
    loop {
        let key = screen
            .key(|size| {
                let input_cols = size.inner().saturating_sub(4);
                let (shown, col) = ing.view(input_cols, mask_all);
                let mut body = vec![
                    Line::new(),
                    Line::new().bold("  Team ingest token (tk_ing_...)"),
                    Line::new().dim("  Hidden while typing. Saved locally with mode 0600."),
                    Line::new(),
                    Line::new().accent("  ▸ ").plain(&shown),
                    Line::new(),
                ];
                if let Some(msg) = &err_msg {
                    body.push(Line::new().add(Ink::Warn, format!("  ! {msg}")));
                }
                Frame {
                    badge,
                    place: "Set up · Tokens",
                    body,
                    footer: "Enter next  ·  Esc back  ·  Ctrl+C quit",
                    cursor: Some((4, 4 + col)),
                }
            })
            .await;
        match key {
            Key::Quit => return FlowAction::Quit,
            Key::Esc => return FlowAction::Back,
            Key::Enter => {
                let val = ing.value().trim().to_string();
                if val.is_empty() {
                    err_msg = Some("Enter an ingest token (tk_ing_...).".into());
                    continue;
                }
                plan.team_ingest_token = val;
                plan.team_status_note = None;
                break;
            }
            other => {
                if ing.press(other) {
                    err_msg = None;
                }
            }
        }
    }

    // Step B: Optional read token (masked)
    let mut rd = Editor::new(&plan.team_read_token);
    loop {
        let key = screen
            .key(|size| {
                let input_cols = size.inner().saturating_sub(4);
                let (shown, col) = rd.view(input_cols, mask_all);
                Frame {
                    badge,
                    place: "Set up · Tokens",
                    body: vec![
                        Line::new(),
                        Line::new().bold("  Optional read token (tk_rd_...) for search & MCP"),
                        Line::new()
                            .dim("  Hidden while typing. Leave blank and press Enter to skip."),
                        Line::new(),
                        Line::new().accent("  ▸ ").plain(&shown),
                    ],
                    footer: "Enter save  ·  Esc back  ·  Ctrl+C quit",
                    cursor: Some((4, 4 + col)),
                }
            })
            .await;
        match key {
            Key::Quit => return FlowAction::Quit,
            Key::Esc => return FlowAction::Back,
            Key::Enter => {
                plan.team_read_token = rd.value().trim().to_string();
                return FlowAction::Continue;
            }
            other => {
                rd.press(other);
            }
        }
    }
}

async fn edit_sign_in(
    screen: &mut Screen,
    plan: &mut Plan,
    survey: &Survey,
    badge: &'static str,
) -> FlowAction {
    if plan.mode == ArchiveMode::Team {
        return edit_team_tokens(screen, plan, badge).await;
    }
    if plan.db_exists {
        let db_display = in_home(&plan.db_path, &survey.home);
        loop {
            let key = screen
                .key(|size| {
                    let inner = size.inner();
                    Frame {
                        badge,
                        place: "Set up · Sign-in",
                        body: vec![
                            Line::new(),
                            Line::new().bold("  Existing local archive found"),
                            Line::new().dim(format!("  {}", clip(&db_display, inner))),
                            Line::new(),
                            Line::new().plain(
                                "  Your existing dashboard username and password stay untouched.",
                            ),
                            Line::new().dim(
                                "  Reset anytime via `tapekeepd reset-password --handle <name>`.",
                            ),
                            Line::new(),
                            mark(true).bold("Back to review"),
                        ],
                        footer: "Enter / Esc back  ·  Ctrl+C quit",
                        cursor: None,
                    }
                })
                .await;
            match key {
                Key::Enter | Key::Esc => return FlowAction::Back,
                Key::Quit => return FlowAction::Quit,
                _ => {}
            }
        }
    }

    let mut cursor = 0usize;
    loop {
        let pw_label = match &plan.password {
            PasswordMode::AutoGenerate => "Auto-generate strong password (shown once)",
            PasswordMode::Custom(_) => "Custom password set (press Enter to change)",
        };
        let key = screen
            .key(|size| {
                let val_cols = size.inner().saturating_sub(LABEL_COL + 2);
                Frame {
                    badge,
                    place: "Set up · Sign-in",
                    body: vec![
                        Line::new(),
                        Line::new().bold("  Dashboard sign-in for http://127.0.0.1"),
                        Line::new().dim("  Protects your local web console on this computer."),
                        Line::new(),
                        mark(cursor == 0).add(
                            if cursor == 0 { Ink::Bold } else { Ink::Plain },
                            "Done — back to review",
                        ),
                        Line::new(),
                        mark(cursor == 1)
                            .add(
                                if cursor == 1 { Ink::Bold } else { Ink::Dim },
                                pad("Username", LABEL_COL),
                            )
                            .add(
                                if cursor == 1 { Ink::Bold } else { Ink::Plain },
                                clip(&plan.handle, val_cols),
                            ),
                        mark(cursor == 2)
                            .add(
                                if cursor == 2 { Ink::Bold } else { Ink::Dim },
                                pad("Password", LABEL_COL),
                            )
                            .add(
                                if cursor == 2 { Ink::Bold } else { Ink::Plain },
                                clip(pw_label, val_cols),
                            ),
                    ],
                    footer: "↑↓ move   ↵ select   Esc back",
                    cursor: None,
                }
            })
            .await;
        match key {
            Key::Up | Key::Char('k') => cursor = cursor.saturating_sub(1),
            Key::Down | Key::Char('j') => cursor = (cursor + 1).min(2),
            Key::Home => cursor = 0,
            Key::End => cursor = 2,
            Key::Esc => return FlowAction::Back,
            Key::Quit => return FlowAction::Quit,
            Key::Enter => {
                let action = match cursor {
                    0 => return FlowAction::Continue,
                    1 => edit_username(screen, plan, badge).await,
                    2 => edit_password(screen, plan, badge).await,
                    _ => FlowAction::Continue,
                };
                if action == FlowAction::Quit {
                    return FlowAction::Quit;
                }
            }
            _ => {}
        }
    }
}

async fn edit_username(screen: &mut Screen, plan: &mut Plan, badge: &'static str) -> FlowAction {
    let mut editor = Editor::new(&plan.handle);
    let mut err_msg: Option<&'static str> = None;
    loop {
        let key = screen
            .key(|size| {
                let input_cols = size.inner().saturating_sub(4);
                let (shown, col) = editor.view(input_cols, mask_none);
                let mut body = vec![
                    Line::new(),
                    Line::new().bold("  Choose your dashboard username"),
                    Line::new().dim(
                        "  2–32 characters: a-z, 0-9, '.', '_', or '-' (cannot start with '-').",
                    ),
                    Line::new(),
                    Line::new().accent("  ▸ ").plain(&shown),
                    Line::new(),
                ];
                if let Some(msg) = err_msg {
                    body.push(Line::new().add(Ink::Warn, format!("  ! {msg}")));
                }
                Frame {
                    badge,
                    place: "Set up · Username",
                    body,
                    footer: "Enter save  ·  Esc cancel  ·  Ctrl+C quit",
                    cursor: Some((4, 4 + col)),
                }
            })
            .await;
        match key {
            Key::Quit => return FlowAction::Quit,
            Key::Esc => return FlowAction::Back,
            Key::Enter => {
                let typed = editor.value().trim().to_ascii_lowercase();
                if is_valid_handle(&typed) && !typed.starts_with('-') {
                    plan.handle = typed;
                    return FlowAction::Continue;
                }
                err_msg = Some("Use 2–32 chars (a-z, 0-9, '.', '_', '-'), not starting with '-'.");
            }
            other => {
                if editor.press(other) {
                    err_msg = None;
                }
            }
        }
    }
}

async fn edit_password(screen: &mut Screen, plan: &mut Plan, badge: &'static str) -> FlowAction {
    let mut cursor = usize::from(matches!(plan.password, PasswordMode::Custom(_)));
    loop {
        let key = screen
            .key(|_| Frame {
                badge,
                place: "Set up · Password",
                body: vec![
                    Line::new(),
                    Line::new().bold("  How should your dashboard password be set?"),
                    Line::new(),
                    mark(cursor == 0).add(
                        if cursor == 0 { Ink::Bold } else { Ink::Plain },
                        "Generate a strong random password (recommended)",
                    ),
                    Line::new().dim("    Shown once in the summary after setup finishes."),
                    Line::new(),
                    mark(cursor == 1).add(
                        if cursor == 1 { Ink::Bold } else { Ink::Plain },
                        "Choose your own password",
                    ),
                    Line::new().dim(format!(
                        "    At least {MIN_PASSWORD_BYTES} characters, hidden while you type."
                    )),
                ],
                footer: "Enter choose  ·  ↑↓ move  ·  Esc back  ·  Ctrl+C quit",
                cursor: None,
            })
            .await;
        match key {
            Key::Up => cursor = cursor.saturating_sub(1),
            Key::Down => cursor = (cursor + 1).min(1),
            Key::Esc => return FlowAction::Back,
            Key::Quit => return FlowAction::Quit,
            Key::Enter => {
                if cursor == 0 {
                    plan.password = PasswordMode::AutoGenerate;
                    return FlowAction::Continue;
                }
                return enter_custom_password(screen, plan, badge).await;
            }
            _ => {}
        }
    }
}

async fn enter_custom_password(
    screen: &mut Screen,
    plan: &mut Plan,
    badge: &'static str,
) -> FlowAction {
    let mut first = Editor::default();
    let mut confirm = Editor::default();
    let mut on_confirm = false;
    let mut err_msg: Option<String> = None;

    loop {
        let key = screen
            .key(|size| {
                let input_cols = size.inner().saturating_sub(4);
                let (shown, col) = if on_confirm {
                    confirm.view(input_cols, mask_all)
                } else {
                    first.view(input_cols, mask_all)
                };
                let (prompt, hint) = if on_confirm {
                    (
                        "  Confirm your password",
                        "  Type the same password again (hidden).",
                    )
                } else {
                    (
                        "  Enter your dashboard password",
                        "  Minimum 10 characters, hidden while typing.",
                    )
                };
                let mut body = vec![
                    Line::new(),
                    Line::new().bold(prompt),
                    Line::new().dim(hint),
                    Line::new(),
                    Line::new().accent("  ▸ ").plain(&shown),
                    Line::new(),
                ];
                if let Some(msg) = &err_msg {
                    body.push(Line::new().add(Ink::Warn, format!("  ! {msg}")));
                }
                Frame {
                    badge,
                    place: "Set up · Password",
                    body,
                    footer: "Enter continue  ·  Esc back  ·  Ctrl+C quit",
                    cursor: Some((4, 4 + col)),
                }
            })
            .await;
        match key {
            Key::Quit => return FlowAction::Quit,
            Key::Esc => {
                if on_confirm {
                    on_confirm = false;
                    confirm = Editor::default();
                    err_msg = None;
                } else {
                    return FlowAction::Back;
                }
            }
            Key::Enter => {
                if !on_confirm {
                    let val = first.value();
                    if val.len() < MIN_PASSWORD_BYTES {
                        err_msg = Some(format!(
                            "Too short — use at least {MIN_PASSWORD_BYTES} characters."
                        ));
                        continue;
                    }
                    on_confirm = true;
                    err_msg = None;
                } else if confirm.value() == first.value() {
                    plan.password = PasswordMode::Custom(first.value());
                    return FlowAction::Continue;
                } else {
                    first = Editor::default();
                    confirm = Editor::default();
                    on_confirm = false;
                    err_msg = Some("Passwords did not match. Try again.".into());
                }
            }
            other => {
                let changed = if on_confirm {
                    confirm.press(other)
                } else {
                    first.press(other)
                };
                if changed {
                    err_msg = None;
                }
            }
        }
    }
}

async fn edit_capture(
    screen: &mut Screen,
    plan: &mut Plan,
    survey: &Survey,
    badge: &'static str,
) -> FlowAction {
    let folders: Vec<PathBuf> = survey
        .extra_claude_folders
        .iter()
        .take(3)
        .cloned()
        .collect();
    let total_items = 2 + folders.len(); // 0: Done, 1: Repo scope, 2..: extra Claude folders
    let mut cursor = 0usize;

    loop {
        let key = screen
            .key(|size| {
                let inner = size.inner();
                let val_cols = inner.saturating_sub(LABEL_COL + 2);
                let repo_desc = if plan.capture_all_repos {
                    "All repos (honoring .traceignore)".into()
                } else if plan.allowed_repos.is_empty() {
                    "Specific repos (none set — Enter to add)".into()
                } else {
                    plan.allowed_repos.join(", ")
                };
                let mut body = vec![
                    Line::new(),
                    Line::new().bold("  What should Tapekeep capture?"),
                    Line::new().dim("  Secrets are redacted locally before anything is archived."),
                    Line::new(),
                    mark(cursor == 0).add(
                        if cursor == 0 { Ink::Bold } else { Ink::Plain },
                        "Done — back to review",
                    ),
                    Line::new(),
                    mark(cursor == 1)
                        .add(
                            if cursor == 1 { Ink::Bold } else { Ink::Dim },
                            pad("Repos", LABEL_COL),
                        )
                        .add(
                            if cursor == 1 { Ink::Bold } else { Ink::Plain },
                            clip(&repo_desc, val_cols),
                        ),
                ];
                if !folders.is_empty() {
                    body.push(Line::new());
                    body.push(Line::new().dim("  Extra Claude Code profile folders found:"));
                    for (i, folder) in folders.iter().enumerate() {
                        let idx = i + 2;
                        let checked = plan.include_claude_folders.contains(folder);
                        let box_txt = if checked { "[x] " } else { "[ ] " };
                        let shown = in_home(folder, &survey.home);
                        body.push(
                            mark(cursor == idx)
                                .add(if checked { Ink::Good } else { Ink::Dim }, box_txt)
                                .add(
                                    if cursor == idx { Ink::Bold } else { Ink::Plain },
                                    clip(&shown, inner.saturating_sub(10)),
                                ),
                        );
                    }
                }
                Frame {
                    badge,
                    place: "Set up · Capture",
                    body,
                    footer: if folders.is_empty() {
                        "↑↓ move   ↵ select   Esc back"
                    } else {
                        "↑↓ move   Space toggle   ↵ confirm   Esc back"
                    },
                    cursor: None,
                }
            })
            .await;

        match key {
            Key::Up | Key::Char('k') => cursor = cursor.saturating_sub(1),
            Key::Down | Key::Char('j') => cursor = (cursor + 1).min(total_items.saturating_sub(1)),
            Key::Home => cursor = 0,
            Key::End => cursor = total_items.saturating_sub(1),
            Key::Esc => return FlowAction::Back,
            Key::Quit => return FlowAction::Quit,
            Key::Char(' ') => {
                if cursor == 1 {
                    plan.capture_all_repos = !plan.capture_all_repos;
                } else if cursor >= 2
                    && let Some(folder) = folders.get(cursor - 2)
                    && !plan.include_claude_folders.remove(folder)
                {
                    plan.include_claude_folders.insert(folder.clone());
                }
            }
            Key::Enter => match cursor {
                0 => return FlowAction::Continue,
                1 => {
                    if edit_repo_scope(screen, plan, badge).await == FlowAction::Quit {
                        return FlowAction::Quit;
                    }
                }
                idx if idx >= 2 => {
                    if let Some(folder) = folders.get(idx - 2)
                        && !plan.include_claude_folders.remove(folder)
                    {
                        plan.include_claude_folders.insert(folder.clone());
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}

async fn edit_repo_scope(screen: &mut Screen, plan: &mut Plan, badge: &'static str) -> FlowAction {
    let mut cursor = usize::from(!plan.capture_all_repos);
    loop {
        let key = screen
            .key(|_| Frame {
                badge,
                place: "Set up · Repos",
                body: vec![
                    Line::new(),
                    Line::new().bold("  Which repositories should be archived?"),
                    Line::new(),
                    mark(cursor == 0).add(
                        if cursor == 0 { Ink::Bold } else { Ink::Plain },
                        "All discovered repos (recommended)",
                    ),
                    Line::new()
                        .dim("    Still honors .traceignore and client-side secret redaction."),
                    Line::new(),
                    mark(cursor == 1).add(
                        if cursor == 1 { Ink::Bold } else { Ink::Plain },
                        "Only specific repos (allowlist)",
                    ),
                    Line::new().dim("    Enter repo slugs like github.com/acme/api."),
                ],
                footer: "Enter choose  ·  ↑↓ move  ·  Esc back  ·  Ctrl+C quit",
                cursor: None,
            })
            .await;
        match key {
            Key::Up => cursor = cursor.saturating_sub(1),
            Key::Down => cursor = (cursor + 1).min(1),
            Key::Esc => return FlowAction::Back,
            Key::Quit => return FlowAction::Quit,
            Key::Enter => {
                if cursor == 0 {
                    plan.capture_all_repos = true;
                    plan.team_status_note = None;
                    return FlowAction::Continue;
                }
                return edit_repo_allowlist(screen, plan, badge).await;
            }
            _ => {}
        }
    }
}

async fn edit_repo_allowlist(
    screen: &mut Screen,
    plan: &mut Plan,
    badge: &'static str,
) -> FlowAction {
    let mut editor = Editor::new(&plan.allowed_repos.join(", "));
    let mut err_msg: Option<&'static str> = None;
    loop {
        let key = screen
            .key(|size| {
                let input_cols = size.inner().saturating_sub(4);
                let (shown, col) = editor.view(input_cols, mask_none);
                let mut body = vec![
                    Line::new(),
                    Line::new().bold("  Allowed repo slugs (comma-separated)"),
                    Line::new().dim("  Example: github.com/acme/api, github.com/acme/web"),
                    Line::new(),
                    Line::new().accent("  ▸ ").plain(&shown),
                    Line::new(),
                ];
                if let Some(msg) = err_msg {
                    body.push(Line::new().add(Ink::Warn, format!("  ! {msg}")));
                }
                Frame {
                    badge,
                    place: "Set up · Repos",
                    body,
                    footer: "Enter save  ·  Esc back  ·  Ctrl+C quit",
                    cursor: Some((4, 4 + col)),
                }
            })
            .await;
        match key {
            Key::Quit => return FlowAction::Quit,
            Key::Esc => return FlowAction::Back,
            Key::Enter => {
                let repos: Vec<String> = editor
                    .value()
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if repos.is_empty() {
                    err_msg = Some("Enter at least one repo slug, or press Esc for All repos.");
                    continue;
                }
                plan.capture_all_repos = false;
                plan.allowed_repos = repos;
                plan.team_status_note = None;
                return FlowAction::Continue;
            }
            other => {
                if editor.press(other) {
                    err_msg = None;
                }
            }
        }
    }
}

async fn edit_address(
    screen: &mut Screen,
    plan: &mut Plan,
    ctx: &SetupContext<'_>,
    badge: &'static str,
) -> FlowAction {
    let mut editor = Editor::new(&plan.port.to_string());
    let mut err_msg: Option<String> = None;
    loop {
        let key = screen
            .key(|size| {
                let input_cols = size.inner().saturating_sub(21);
                let (shown, col) = editor.view(input_cols, mask_none);
                let mut body = vec![
                    Line::new(),
                    Line::new().bold("  Local loopback port for tapekeepd"),
                    Line::new().dim("  Binds only to 127.0.0.1 (never exposed to the network)."),
                    Line::new(),
                    Line::new()
                        .accent("  ▸ ")
                        .dim("http://127.0.0.1:")
                        .plain(&shown),
                    Line::new(),
                ];
                if let Some(msg) = &err_msg {
                    for line in wrap(msg, size.inner().saturating_sub(4), 3) {
                        body.push(Line::new().add(Ink::Warn, format!("  ! {line}")));
                    }
                }
                Frame {
                    badge,
                    place: "Set up · Address",
                    body,
                    footer: "Enter check & save  ·  Esc cancel  ·  Ctrl+C quit",
                    cursor: Some((4, 21 + col)),
                }
            })
            .await;
        match key {
            Key::Quit => return FlowAction::Quit,
            Key::Esc => return FlowAction::Back,
            Key::Enter => {
                let parsed: u16 = match editor.value().trim().parse() {
                    Ok(p) if p >= 1024 => p,
                    Ok(_) => {
                        err_msg = Some("Pick a non-privileged port between 1024 and 65535.".into());
                        continue;
                    }
                    Err(_) => {
                        err_msg = Some("Enter a port number between 1024 and 65535.".into());
                        continue;
                    }
                };
                if is_port_free(parsed) {
                    plan.port = parsed;
                    plan.port_note = Some("free".into());
                    return FlowAction::Continue;
                }
                let http = match crate::build_pinned_client() {
                    Ok(c) => c,
                    Err(e) => {
                        err_msg = Some(e.to_string());
                        continue;
                    }
                };
                let places = Places {
                    config_dir: ctx.config_dir,
                    db_path: &plan.db_path,
                    saved_url: None,
                    command: UP,
                };
                let check = screen
                    .wait(
                        |_, spin| Frame {
                            badge,
                            place: "Set up · Address",
                            body: vec![
                                Line::new(),
                                Line::new()
                                    .accent(format!("  {spin} "))
                                    .bold(format!("Checking 127.0.0.1:{parsed}")),
                            ],
                            footer: "Esc cancel  ·  Ctrl+C quit",
                            cursor: None,
                        },
                        async { places.refuse_stranger(&http, parsed).await },
                    )
                    .await;
                match check {
                    Waited::Quit => return FlowAction::Quit,
                    Waited::Back => continue,
                    Waited::Done(Ok(())) => {
                        plan.port = parsed;
                        plan.port_note = Some("running Tapekeep".into());
                        return FlowAction::Continue;
                    }
                    Waited::Done(Err(e)) => {
                        err_msg = Some(format!("Port {parsed} is busy ({})", e.message));
                    }
                }
            }
            other => {
                if editor.press(other) {
                    err_msg = None;
                }
            }
        }
    }
}

async fn edit_background(screen: &mut Screen, plan: &mut Plan, badge: &'static str) -> FlowAction {
    let mut cursor = usize::from(!plan.background);
    loop {
        let key = screen
            .key(|_| Frame {
                badge,
                place: "Set up · Background",
                body: vec![
                    Line::new(),
                    Line::new().bold("  Keep archiving new sessions automatically?"),
                    Line::new(),
                    mark(cursor == 0).add(
                        if cursor == 0 { Ink::Bold } else { Ink::Plain },
                        "Record automatically in the background (recommended)",
                    ),
                    Line::new()
                        .dim("    Uses systemd / launchd when available, or a quiet watcher."),
                    Line::new(),
                    mark(cursor == 1).add(
                        if cursor == 1 { Ink::Bold } else { Ink::Plain },
                        "One-time import only",
                    ),
                    Line::new()
                        .dim("    Imports existing logs now; no background watcher started."),
                ],
                footer: "Enter choose  ·  ↑↓ move  ·  Esc back  ·  Ctrl+C quit",
                cursor: None,
            })
            .await;
        match key {
            Key::Up => cursor = cursor.saturating_sub(1),
            Key::Down => cursor = (cursor + 1).min(1),
            Key::Esc => return FlowAction::Back,
            Key::Quit => return FlowAction::Quit,
            Key::Enter => {
                plan.background = cursor == 0;
                return FlowAction::Continue;
            }
            _ => {}
        }
    }
}

// Live apply screen & execution -----------------------------------------------

fn view_apply(
    size: Size,
    badge: &'static str,
    spin: char,
    progress: &Arc<Mutex<ApplyProgress>>,
    facts: &Arc<Mutex<Facts>>,
) -> Frame {
    let prog = progress
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let snap = facts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .snapshot();
    let detail_cols = size.inner().saturating_sub(24);
    let mut body = vec![
        Line::new(),
        Line::new().bold(format!("  {}", clip(&prog.heading, size.inner()))),
        Line::new(),
    ];
    for (idx, step) in prog.steps.iter().enumerate() {
        let (glyph, ink) = match step.state {
            StepState::Pending => ("·".to_string(), Ink::Dim),
            StepState::Active => (spin.to_string(), Ink::Accent),
            StepState::Done => ("✓".to_string(), Ink::Good),
            StepState::Failed => ("✗".to_string(), Ink::Bad),
        };
        let mut detail = step.detail.clone();
        if idx == 1 && step.state == StepState::Active && snap.secrets > 0 {
            let word = if snap.secrets == 1 {
                "secret"
            } else {
                "secrets"
            };
            detail = format!("{detail} · {} {word} masked", number(snap.secrets));
        }
        body.push(
            Line::new()
                .add(ink, format!("  {glyph} "))
                .add(
                    if step.state == StepState::Pending {
                        Ink::Dim
                    } else {
                        Ink::Bold
                    },
                    pad(step.label, 18),
                )
                .add(
                    if step.state == StepState::Failed {
                        Ink::Bad
                    } else {
                        Ink::Dim
                    },
                    clip(&detail, detail_cols),
                ),
        );
    }
    body.push(Line::new());
    body.push(
        Line::new().dim("  Original session logs are untouched. Secrets stay redacted locally."),
    );
    Frame {
        badge,
        place: "Setting up…",
        body,
        footer: "Ctrl+C quit",
        cursor: None,
    }
}

async fn show_apply_error(screen: &mut Screen, badge: &'static str, err: &CliError) -> FlowAction {
    let mut cursor = 0usize;
    loop {
        let key = screen
            .key(|size| {
                let inner = size.inner();
                let mut body = vec![
                    Line::new(),
                    Line::new().add(Ink::Bad, "  ✗ Setup could not finish"),
                    Line::new(),
                ];
                for line in wrap(&err.message, inner.saturating_sub(4), 3) {
                    body.push(Line::new().plain(format!("    {line}")));
                }
                if !err.hint.is_empty() {
                    for line in wrap(&err.hint, inner.saturating_sub(4), 2) {
                        body.push(Line::new().dim(format!("    {line}")));
                    }
                }
                body.push(Line::new());
                body.push(mark(cursor == 0).add(
                    if cursor == 0 { Ink::Bold } else { Ink::Plain },
                    "Retry setup",
                ));
                body.push(mark(cursor == 1).add(
                    if cursor == 1 { Ink::Bold } else { Ink::Plain },
                    "Back to settings",
                ));
                Frame {
                    badge,
                    place: "Setup failed",
                    body,
                    footer: "↑↓ move   ↵ select   Esc back",
                    cursor: None,
                }
            })
            .await;
        match key {
            Key::Up | Key::Char('k') | Key::Home => cursor = cursor.saturating_sub(1),
            Key::Down | Key::Char('j') | Key::End => cursor = (cursor + 1).min(1),
            Key::Esc => return FlowAction::Back,
            Key::Quit => return FlowAction::Quit,
            Key::Enter => {
                return if cursor == 0 {
                    FlowAction::Continue
                } else {
                    FlowAction::Back
                };
            }
            _ => {}
        }
    }
}

async fn apply_plan(
    ctx: &SetupContext<'_>,
    plan: &Plan,
    progress: Arc<Mutex<ApplyProgress>>,
    facts: Arc<Mutex<Facts>>,
) -> Result<Applied, CliError> {
    let applied = match plan.mode {
        ArchiveMode::Local => apply_local(ctx, plan, progress, facts).await?,
        ArchiveMode::Team => apply_team(ctx, plan, progress, facts).await?,
    };
    if let Some(dir) = ctx.opts.path_hint.as_deref().filter(|d| !d.is_empty()) {
        let _ = persist_path_hint(&crate::home_dir(), dir);
    }
    Ok(applied)
}

/// Persists `bin_dir` to the user's shell rc file (skipping symlinks and duplicates), using the
/// exact `# added by the Tapekeep installer` marker that `install.sh --uninstall` knows how to remove.
fn persist_path_hint(home: &Path, bin_dir: &str) -> std::io::Result<()> {
    let shell = std::env::var("SHELL").unwrap_or_default();
    let shell_name = Path::new(&shell)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sh");
    if shell_name == "fish" {
        let _ = std::process::Command::new("fish")
            .args([
                "-c",
                &format!("fish_add_path {}", crate::quoting::command(&[bin_dir])),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        return Ok(());
    }
    let rc_name = match shell_name {
        "zsh" => ".zshrc",
        "bash" => {
            if cfg!(target_os = "macos")
                || home.join(".bash_profile").exists() && !home.join(".bashrc").exists()
            {
                ".bash_profile"
            } else {
                ".bashrc"
            }
        }
        _ => ".profile",
    };
    let rc_path = home.join(rc_name);
    if fs::symlink_metadata(&rc_path).is_ok_and(|m| m.file_type().is_symlink() || !m.is_file()) {
        return Ok(());
    }
    let existing = fs::read_to_string(&rc_path).unwrap_or_default();
    let rel_dir = bin_dir.strip_prefix(&home.to_string_lossy().into_owned());
    let already = existing.lines().any(|line| {
        let t = line.trim_start();
        !t.starts_with('#')
            && t.contains("PATH")
            && (t.contains(bin_dir)
                || rel_dir.is_some_and(|tail| {
                    t.contains(&format!("$HOME{tail}"))
                        || t.contains(&format!("${{HOME}}{tail}"))
                        || t.contains(&format!("~{tail}"))
                }))
    });
    if already {
        return Ok(());
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    let escaped = bin_dir
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
        .replace('`', "\\`");
    updated.push_str(&format!(
        "export PATH=\"{escaped}:$PATH\" # added by the Tapekeep installer\n"
    ));
    fs::write(&rc_path, updated)
}

async fn apply_local(
    ctx: &SetupContext<'_>,
    plan: &Plan,
    progress: Arc<Mutex<ApplyProgress>>,
    facts: Arc<Mutex<Facts>>,
) -> Result<Applied, CliError> {
    let set = |idx: usize, state: StepState, detail: String| {
        progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(idx, state, detail);
    };

    let port = plan.port;
    let local_url = format!("http://127.0.0.1:{port}");
    let db_path = plan.db_path.clone();

    set(
        0,
        StepState::Active,
        format!("Starting tapekeepd on :{port}…"),
    );
    fs::create_dir_all(ctx.state_dir).map_err(crate::map_anyhow_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(ctx.state_dir, fs::Permissions::from_mode(0o700));
    }
    let only_up = crate::lock_the_start(ctx.state_dir).map_err(crate::map_anyhow_error)?;
    crate::self_update::forget_stopped_server(ctx.state_dir);

    let daemon_bin = crate::resolve_tapekeepd_bin(ctx.opts.tapekeepd.clone());
    let user_name = crate::system_user_name();
    let generated_holder = Mutex::new(None);
    let preset_pw = match &plan.password {
        PasswordMode::AutoGenerate => None,
        PasswordMode::Custom(pw) => Some(pw.as_str()),
    };
    let sign_in = crate::SignIn {
        user_name: &user_name,
        typed: Some(&plan.handle),
        preset_password: preset_pw,
        may_ask: false,
        silent: true,
        untold: None,
        generated: Some(&generated_holder),
    };

    let mut cfg = crate::load_config(ctx.config_dir).map_err(crate::map_anyhow_error)?;
    let mut local = cfg.clone();
    local.local_archive = Some(db_path.clone());
    let is_unnamed = cfg.is_unnamed_local_archive();
    if !is_unnamed {
        crate::finish_old_queue_first(ctx.state_dir, &server_id(&cfg), &server_id(&local))
            .map_err(crate::map_anyhow_error)?;
    }

    let new_handle = crate::create_local_archive(&daemon_bin, &db_path, &sign_in).map_err(|e| {
        set(0, StepState::Failed, "Failed to initialize archive".into());
        e.downcast().unwrap_or_else(crate::map_anyhow_error)
    })?;
    let is_new = new_handle.is_some();
    let generated_sign_in = generated_holder
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let own_password_handle = (is_new && preset_pw.is_some()).then(|| plan.handle.clone());

    if is_new {
        first_run::first_import_begins(ctx.state_dir);
    }
    let token_handle = new_handle.as_deref().or(Some(plan.handle.as_str()));
    if is_new || (!is_unnamed && cfg.local_archive != local.local_archive) {
        local.token = None;
        local.read_token = None;
    }
    if is_new || cfg.local_archive != local.local_archive {
        local.namespace = "local".into();
    }
    if local.token.is_none() {
        let tok = crate::mint_local_scoped_token(&daemon_bin, &db_path, token_handle, "ingest")
            .map_err(crate::map_anyhow_error)?;
        local.token = Some(tok);
    }
    if local.read_token.is_none() {
        let read_tok =
            crate::mint_local_scoped_token(&daemon_bin, &db_path, token_handle, "export")
                .map_err(crate::map_anyhow_error)?;
        local.read_token = Some(read_tok);
    }
    local.server_url = Some(local_url.clone());
    local.send_from = None;
    local.capture_all_repos = plan.capture_all_repos;
    if !plan.capture_all_repos {
        local.allowed_repos = plan.allowed_repos.clone();
    }
    for root in &ctx.opts.workspace {
        let root = std::path::absolute(root).map_err(crate::map_anyhow_error)?;
        if !local.workspace_roots.contains(&root) {
            local.workspace_roots.push(root);
        }
    }
    crate::merge_harness_dirs(&mut local.harness_dirs, ctx.cli_harness_dirs);
    for folder in &plan.include_claude_folders {
        crate::add_harness_path_to_config(&mut local, HarnessKind::ClaudeCode, folder);
    }
    crate::keep_folders_from_the_shell(&mut local);

    let http = crate::build_pinned_client().map_err(crate::map_anyhow_error)?;
    let saved_url = cfg.url_of_archive(&db_path).map(str::to_string);
    let places = Places {
        config_dir: ctx.config_dir,
        db_path: &db_path,
        saved_url: saved_url.as_deref(),
        command: UP,
    };
    places.refuse_stranger(&http, port).await?;

    let program = std::env::current_exe().map_err(crate::map_anyhow_error)?;
    let programs = [program.as_path(), daemon_bin.as_path()];
    let once = !plan.background;
    let services_fit =
        !once && background::services_fit(ctx.config_dir, ctx.state_dir, &db_path, programs);
    let mut use_service = services_fit || places.starts_elsewhere_at_login(port);
    let _moved = places.move_to(&http, port).await?;
    let outdated = places.stop_outdated(&http, port, &daemon_bin).await?;
    if outdated == Some(StartedBy::Service) && places.starts_at_login() {
        use_service = true;
    }
    if use_service && !once {
        let _ = places.hand_over_to_service(&http).await;
    }

    let mut queue =
        Queue::open(ctx.state_dir, Limits::default()).map_err(crate::map_anyhow_error)?;
    if is_unnamed {
        queue
            .move_uploads(&server_id(&cfg), &server_id(&local))
            .map_err(crate::map_anyhow_error)?;
    }
    let saved = save_changes(ctx.config_dir, &cfg, &local, Server::Chosen)?;
    queue.resume().map_err(crate::map_anyhow_error)?;
    drop(queue);
    cfg = saved.config;

    let bg_service = use_service.then(|| {
        let server = crate::ServiceInstallOptions {
            dry_run: false,
            enable: true,
            with_watcher: false,
            interval_secs: ctx.opts.interval_secs,
            with_local_daemon: true,
            port,
            db_path: Some(db_path.clone()),
            tapekeepd_bin: Some(daemon_bin.clone()),
        };
        crate::try_user_services(&server, ctx.config_dir, ctx.state_dir)
    });

    let mut is_up = places
        .running(&http)
        .await
        .is_some_and(|own| own.is_on(port));
    if !is_up && let Some(service) = bg_service.as_ref().filter(|s| s.enabled) {
        match service_starts(&http, &db_path, port, &service.unit_names[0]).await {
            ServiceStart::Up => is_up = true,
            ServiceStart::Ended => {}
            ServiceStart::Silent => {
                set(0, StepState::Failed, "Server did not answer in time".into());
                return Err(CliError::new(
                    E_SERVER_UNREACHABLE,
                    format!("the background service started, but {local_url} did not answer yet"),
                    "Run `tapekeep down` and try `tapekeep setup` again.",
                ));
            }
        }
    }
    if !is_up {
        let log_path = ctx.state_dir.join("tapekeepd.log");
        let start = Start {
            places: &places,
            daemon_bin: &daemon_bin,
            log_path: &log_path,
            port,
        };
        start.run(&http).await.map_err(|e| {
            set(0, StepState::Failed, "Failed to start tapekeepd".into());
            e.downcast().unwrap_or_else(crate::map_anyhow_error)
        })?;
    }
    drop(only_up);
    set(0, StepState::Done, format!("{local_url} (running)"));

    // Step 2: Import & redact
    set(
        1,
        StepState::Active,
        "Scanning newest sessions first…".into(),
    );
    let redactor = Arc::new(
        crate::load_redactor(ctx.config_dir, ctx.state_dir).map_err(crate::map_anyhow_error)?,
    );
    let global_ignore =
        crate::load_global_traceignore(ctx.config_dir).map_err(crate::map_anyhow_error)?;
    let collecting = Collecting {
        state_dir: ctx.state_dir,
        redactor: &redactor,
        ignore: &global_ignore,
        http: &http,
        facts: Some(&facts),
    };
    let import_began = Utc::now();
    let mut collector = collecting
        .start(Limits::default())
        .await
        .map_err(crate::map_anyhow_error)?;
    let mut amp_server = AmpServer::new(ctx.state_dir, ctx.config_dir, once);
    let _collected = match &mut collector {
        Some(collector) => {
            let progress_cb = Arc::clone(&progress);
            let res = collecting
                .run(&cfg, collector, &mut amp_server, move |p: Progress| {
                    let detail = if p.logs == 0 {
                        "No session logs found yet".into()
                    } else {
                        format!("{} of {} session logs", number(p.done), number(p.logs))
                    };
                    progress_cb
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .set(1, StepState::Active, detail);
                })
                .await
                .map_err(|e| {
                    set(1, StepState::Failed, "Import interrupted".into());
                    crate::map_anyhow_error(e)
                })?;
            Some(res)
        }
        None => None,
    };
    let was_free = collector.take().is_some();
    if _collected.is_some() {
        first_run::import_is_done(ctx.state_dir, import_began);
    }

    let snap = facts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .snapshot();
    let import_summary = if snap.sessions == 0 && _collected.as_ref().is_some_and(|c| c.logs == 0) {
        "No existing logs yet (ready for new sessions)".into()
    } else if snap.secrets > 0 {
        format!(
            "{} sessions · {} secrets masked",
            number(snap.sessions),
            number(snap.secrets)
        )
    } else if snap.sessions > 0 {
        format!("{} sessions archived", number(snap.sessions))
    } else {
        "Archive up to date".into()
    };
    set(1, StepState::Done, import_summary);

    // Step 3: Background watcher
    let mut warnings = Vec::new();
    let mut watcher_service = None;
    let recorder = if once {
        set(2, StepState::Done, "Skipped (one-time import)".into());
        Recorder::Nobody
    } else if was_free {
        set(2, StepState::Active, "Enabling background recorder…".into());
        let server_is_service = bg_service.as_ref().is_some_and(|s| s.enabled);
        if services_fit && server_is_service {
            let watcher = crate::ServiceInstallOptions {
                dry_run: false,
                enable: true,
                with_watcher: true,
                interval_secs: ctx.opts.interval_secs,
                with_local_daemon: false,
                port,
                db_path: None,
                tapekeepd_bin: None,
            };
            let mut service = crate::try_user_services(&watcher, ctx.config_dir, ctx.state_dir);
            if service.enabled
                && !background::service_records(ctx.state_dir, &service.unit_names[0]).await
            {
                service.enabled = false;
                let _ = crate::remove_services(&service.written_paths);
            }
            watcher_service = Some(service);
        }
        if watcher_service.as_ref().is_some_and(|s| s.enabled) {
            set(2, StepState::Done, "Running via user service".into());
            Recorder::Service
        } else {
            match background::start_detached(
                &program,
                ctx.config_dir,
                ctx.state_dir,
                ctx.opts.interval_secs,
            )
            .await
            {
                Ok(w) => {
                    set(
                        2,
                        StepState::Done,
                        format!("Recording in background (pid {})", w.pid),
                    );
                    Recorder::Detached(w.pid)
                }
                Err(e) => {
                    warnings.push(format!("Background watcher did not start: {e}"));
                    set(2, StepState::Done, "Manual `tapekeep watch` needed".into());
                    Recorder::Nobody
                }
            }
        }
    } else {
        let rec = Recorder::now(ctx.config_dir, ctx.state_dir).await;
        set(
            2,
            StepState::Done,
            "Already recording in the background".into(),
        );
        rec
    };

    let search_suggestion = pick_search_suggestion(
        &http,
        &local_url,
        cfg.read_token.as_deref(),
        &snap.words_to_try,
    )
    .await;

    let queue = QueueStatus::read(ctx.state_dir, &server_id(&cfg)).ok();
    if let Some(q) = queue
        && !q.all_archived()
    {
        warnings.push("Some queued events are still syncing in the background.".into());
    }

    Ok(Applied {
        mode: ArchiveMode::Local,
        console_url: format!("{local_url}/sessions"),
        url: local_url,
        db_path: Some(db_path),
        read_token_saved: cfg.read_token.is_some(),
        recorder,
        is_once: once,
        stops_at_logout: recorder == Recorder::Service && background::stops_at_logout(),
        facts: snap,
        own_password_handle,
        generated_sign_in,
        team_actor: None,
        search_suggestion,
        warnings,
    })
}

async fn apply_team(
    ctx: &SetupContext<'_>,
    plan: &Plan,
    progress: Arc<Mutex<ApplyProgress>>,
    facts: Arc<Mutex<Facts>>,
) -> Result<Applied, CliError> {
    let set = |idx: usize, state: StepState, detail: String| {
        progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(idx, state, detail);
    };

    let valid = crate::validate_server_url(&plan.team_url).map_err(crate::map_anyhow_error)?;
    let base_url = valid.as_str().trim_end_matches('/').to_string();
    let tok = plan.team_ingest_token.trim().to_string();
    if tok.is_empty() {
        return Err(CliError::new(
            E_AUTH_REQUIRED,
            "missing team ingest token (tk_ing_...)",
            "Select Tokens and paste your ingest token.",
        ));
    }

    set(0, StepState::Active, format!("Verifying {base_url}…"));
    let http = crate::build_pinned_client().map_err(crate::map_anyhow_error)?;
    let before = crate::load_config(ctx.config_dir).map_err(crate::map_anyhow_error)?;
    let mut cfg = before.clone();
    cfg.switch_server(ctx.state_dir, &base_url, true)
        .map_err(crate::map_anyhow_error)?;
    let server = proven_url(&http, &base_url, None).await?;
    let ready_resp = http
        .get(format!("{server}/readyz"))
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .send()
        .await
        .map_err(|e| {
            set(0, StepState::Failed, "Server unreachable".into());
            if crate::untrusted_certificate(&e).is_some() {
                return crate::send_error(&e);
            }
            CliError::new(
                E_SERVER_UNREACHABLE,
                format!("could not reach {base_url}/readyz: {e}"),
                "Check the URL, TLS certificate, and network routing.",
            )
        })?;
    let _ = crate::check_http_response(ready_resp).await?;

    let me = crate::token_owner(&http, &server, &tok).await?;
    let read_token =
        (!plan.team_read_token.trim().is_empty()).then(|| plan.team_read_token.trim().to_string());
    if let Some(rt) = &read_token {
        let owner = crate::token_owner(&http, &server, rt).await?;
        if owner["token_scope"] == "ingest" {
            return Err(CliError::new(
                E_FORBIDDEN,
                "read token got an upload token (tk_ing_...), which cannot search",
                "Use a token minted with `--scope read` (tk_rd_...).",
            ));
        }
    }
    let actor = me
        .get("actor_handle")
        .and_then(|v| v.as_str())
        .unwrap_or("member")
        .to_string();

    cfg.token = Some(tok);
    if read_token.is_some() || cfg.server_url.as_deref() != Some(base_url.as_str()) {
        cfg.read_token = read_token;
    }
    cfg.server_url = Some(base_url.clone());
    cfg.capture_all_repos = plan.capture_all_repos;
    if !plan.capture_all_repos {
        cfg.allowed_repos = plan.allowed_repos.clone();
    }
    for root in &ctx.opts.workspace {
        if !cfg.workspace_roots.contains(root) {
            cfg.workspace_roots.push(root.clone());
        }
    }
    crate::merge_harness_dirs(&mut cfg.harness_dirs, ctx.cli_harness_dirs);
    for folder in &plan.include_claude_folders {
        crate::add_harness_path_to_config(&mut cfg, HarnessKind::ClaudeCode, folder);
    }
    crate::keep_folders_from_the_shell(&mut cfg);
    let saved = save_changes(ctx.config_dir, &before, &cfg, Server::Chosen)?;
    cfg = saved.config;
    set(0, StepState::Done, format!("Connected as @{actor}"));

    // Step 2: Backfill & redact
    set(
        1,
        StepState::Active,
        "Redacting and uploading sessions…".into(),
    );
    let redactor = Arc::new(
        crate::load_redactor(ctx.config_dir, ctx.state_dir).map_err(crate::map_anyhow_error)?,
    );
    let global_ignore =
        crate::load_global_traceignore(ctx.config_dir).map_err(crate::map_anyhow_error)?;
    let _ = Queue::open(ctx.state_dir, Limits::default()).and_then(|mut q| q.resume());
    let collecting = Collecting {
        state_dir: ctx.state_dir,
        redactor: &redactor,
        ignore: &global_ignore,
        http: &http,
        facts: Some(&facts),
    };
    let mut collector = collecting
        .start(Limits::default())
        .await
        .map_err(crate::map_anyhow_error)?;
    let _collected = match &mut collector {
        Some(collector) => {
            let progress_cb = Arc::clone(&progress);
            let res = collecting
                .run(
                    &cfg,
                    collector,
                    &mut AmpServer::new(ctx.state_dir, ctx.config_dir, !plan.background),
                    move |p: Progress| {
                        let detail =
                            format!("{} of {} session logs", number(p.done), number(p.logs));
                        progress_cb
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .set(1, StepState::Active, detail);
                    },
                )
                .await
                .map_err(crate::map_anyhow_error)?;
            Some(res)
        }
        None => None,
    };
    drop(collector);
    let snap = facts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .snapshot();
    set(
        1,
        StepState::Done,
        if snap.sessions > 0 {
            format!("{} sessions synced", number(snap.sessions))
        } else {
            "Up to date".into()
        },
    );

    // Step 3: Watcher service
    let mut warnings = Vec::new();
    let recorder = if !plan.background {
        set(2, StepState::Done, "Skipped (one-time sync)".into());
        Recorder::Nobody
    } else if cfg!(windows) {
        set(2, StepState::Done, "Run `tapekeep watch` on Windows".into());
        warnings.push("Background team watcher requires `tapekeep watch` on Windows.".into());
        Recorder::Nobody
    } else {
        set(2, StepState::Active, "Enabling background watcher…".into());
        match crate::install_user_services(
            &crate::ServiceInstallOptions {
                dry_run: false,
                enable: true,
                with_watcher: true,
                interval_secs: ctx.opts.interval_secs,
                with_local_daemon: false,
                port: DEFAULT_PORT,
                db_path: None,
                tapekeepd_bin: None,
            },
            ctx.config_dir,
            ctx.state_dir,
        ) {
            Ok(svc) if svc.enabled => {
                set(2, StepState::Done, "Running via user service".into());
                Recorder::Service
            }
            Ok(svc) => {
                let note = svc
                    .enable_note
                    .unwrap_or_else(|| "run `tapekeep watch` in a terminal".into());
                set(
                    2,
                    StepState::Done,
                    "Service not active; use `tapekeep watch`".into(),
                );
                warnings.push(format!("Background watcher service: {note}"));
                Recorder::Nobody
            }
            Err(e) => {
                set(2, StepState::Done, "Use `tapekeep watch`".into());
                warnings.push(format!("Could not install watcher service: {e}"));
                Recorder::Nobody
            }
        }
    };

    let search_suggestion = pick_search_suggestion(
        &http,
        &base_url,
        cfg.read_token.as_deref(),
        &snap.words_to_try,
    )
    .await;

    Ok(Applied {
        mode: ArchiveMode::Team,
        console_url: format!("{base_url}/sessions"),
        url: base_url,
        db_path: None,
        read_token_saved: cfg.read_token.is_some(),
        recorder,
        is_once: !plan.background,
        stops_at_logout: recorder == Recorder::Service && background::stops_at_logout(),
        facts: snap,
        own_password_handle: None,
        generated_sign_in: None,
        team_actor: Some(actor),
        search_suggestion,
        warnings,
    })
}

async fn pick_search_suggestion(
    http: &crate::Client,
    url: &str,
    read_token: Option<&str>,
    candidates: &[String],
) -> Option<String> {
    let token = read_token?;
    for word in candidates {
        let Ok(mut req_url) = url::Url::parse(&format!("{url}/v1/sessions")) else {
            return None;
        };
        req_url
            .query_pairs_mut()
            .append_pair("q", word)
            .append_pair("limit", "1");
        let Ok(resp) = http
            .get(req_url)
            .bearer_auth(token)
            .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await
        else {
            return None;
        };
        if let Ok(rows) = resp.json::<Vec<serde_json::Value>>().await
            && !rows.is_empty()
        {
            return Some(word.clone());
        }
    }
    None
}

// Connect screen (Step 2 of 2) ------------------------------------------------

enum ConnectDecision {
    Finished(ConnectOutcome),
    Back,
    Quit,
}

async fn run_connect_screen(
    screen: &mut Screen,
    badge: &'static str,
    applied: &Applied,
    clients: &mut [ClientProbe],
    ctx: &SetupContext<'_>,
    home: &Path,
) -> ConnectDecision {
    let detected_indices: Vec<usize> = clients
        .iter()
        .enumerate()
        .filter(|(_, c)| c.detected)
        .map(|(i, _)| i)
        .collect();
    let mut selected: BTreeSet<usize> = BTreeSet::new();
    let can_open_browser =
        applied.mode == ArchiveMode::Local && !ctx.opts.no_open && open::can_open_browser();
    // Rows: [0..detected_indices.len()] = detected clients, then primary action, then optional secondary action.
    let action_start = detected_indices.len();
    let action_count = if can_open_browser { 2 } else { 1 };
    let total_rows = action_start + action_count;
    // Default highlight on the primary action so 1 Enter finishes smoothly!
    let mut cursor = action_start;
    let mut scroll_top = 0usize;

    loop {
        let checked_count = selected.len();
        if cursor < detected_indices.len() {
            if cursor < scroll_top {
                scroll_top = cursor;
            } else if cursor >= scroll_top + 4 {
                scroll_top = cursor - 3;
            }
        }
        let key = screen
            .key(|size| {
                view_connect(
                    size,
                    badge,
                    applied,
                    clients,
                    &detected_indices,
                    &selected,
                    scroll_top,
                    cursor,
                    can_open_browser,
                    checked_count,
                )
            })
            .await;

        match key {
            Key::Up | Key::Char('k') => cursor = cursor.saturating_sub(1),
            Key::Down | Key::Char('j') => cursor = (cursor + 1).min(total_rows.saturating_sub(1)),
            Key::Home => cursor = 0,
            Key::End => cursor = total_rows.saturating_sub(1),
            Key::Esc => return ConnectDecision::Back,
            Key::Quit => return ConnectDecision::Quit,
            Key::Char(' ') => {
                if let Some(&client_idx) = detected_indices.get(cursor)
                    && !clients[client_idx].already_connected
                    && !selected.remove(&client_idx)
                {
                    selected.insert(client_idx);
                }
            }
            Key::Enter => {
                if let Some(&client_idx) = detected_indices.get(cursor) {
                    if !clients[client_idx].already_connected && !selected.remove(&client_idx) {
                        selected.insert(client_idx);
                    }
                } else {
                    let want_open = can_open_browser && cursor == action_start;
                    let chosen: Vec<McpClient> = selected
                        .iter()
                        .filter_map(|&idx| clients.get(idx).map(|c| c.client))
                        .collect();
                    let outcome = connect_selected_clients(ctx, applied, home, &chosen, want_open);
                    return ConnectDecision::Finished(outcome);
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn view_connect(
    size: Size,
    badge: &'static str,
    applied: &Applied,
    clients: &[ClientProbe],
    detected_indices: &[usize],
    selected: &BTreeSet<usize>,
    scroll_top: usize,
    cursor: usize,
    can_open_browser: bool,
    checked_count: usize,
) -> Frame {
    let inner = size.inner();
    let mut body = Vec::with_capacity(BODY);
    body.push(Line::new());
    body.push(
        Line::new()
            .add(Ink::Good, "  ✓ ")
            .bold(clip(&ready_headline(applied), inner.saturating_sub(4))),
    );
    body.push(
        Line::new()
            .dim(format!("    {}", pad("Console", 9)))
            .plain(clip(&applied.console_url, inner.saturating_sub(15))),
    );
    body.push(Line::new());

    if detected_indices.is_empty() {
        body.push(Line::new().dim("  No supported AI coding clients detected yet."));
        body.push(
            Line::new().dim(
                "  Connect any client later with `tapekeep mcp config --client <name> --write`.",
            ),
        );
    } else {
        let mut heading = "  Connect AI coding tools to search your archive via MCP:".to_string();
        if detected_indices.len() > 4 {
            let shown_end = (scroll_top + 4).min(detected_indices.len());
            heading = format!(
                "  Connect AI tools via MCP ({}–{} of {}):",
                scroll_top + 1,
                shown_end,
                detected_indices.len()
            );
        }
        body.push(Line::new().bold(clip(&heading, inner)));

        let path_cols = inner.saturating_sub(24);
        for (pos, &client_idx) in detected_indices.iter().enumerate().skip(scroll_top).take(4) {
            let probe = &clients[client_idx];
            let is_sel = cursor == pos;
            if probe.already_connected {
                body.push(
                    mark(is_sel)
                        .add(Ink::Good, "✓ ")
                        .add(
                            if is_sel { Ink::Bold } else { Ink::Plain },
                            pad(probe.client.display_name(), 14),
                        )
                        .dim(clip("already connected", path_cols)),
                );
            } else {
                let checked = selected.contains(&client_idx);
                let box_txt = if checked { "[x] " } else { "[ ] " };
                body.push(
                    mark(is_sel)
                        .add(if checked { Ink::Good } else { Ink::Dim }, box_txt)
                        .add(
                            if is_sel { Ink::Bold } else { Ink::Plain },
                            pad(probe.client.display_name(), 14),
                        )
                        .dim(clip(&probe.display_path, path_cols)),
                );
            }
        }
    }

    let action_start = detected_indices.len();
    let clients_word = if checked_count == 1 {
        "1 client"
    } else {
        "clients"
    };
    let primary_label = match (can_open_browser, checked_count) {
        (true, 0) => "Open Tapekeep in browser".to_string(),
        (true, 1) => "Connect 1 client & open Tapekeep in browser".to_string(),
        (true, n) => format!("Connect {n} {clients_word} & open Tapekeep in browser"),
        (false, 0) => "Finish setup".to_string(),
        (false, 1) => "Connect 1 client & finish".to_string(),
        (false, n) => format!("Connect {n} {clients_word} & finish"),
    };
    if body.len() + usize::from(can_open_browser) + 2 <= BODY {
        body.push(Line::new());
    }
    body.push(mark(cursor == action_start).add(
        if cursor == action_start {
            Ink::Bold
        } else {
            Ink::Plain
        },
        clip(&primary_label, inner.saturating_sub(4)),
    ));
    if can_open_browser && body.len() < BODY {
        let secondary_label = match checked_count {
            0 => "Finish without opening browser".to_string(),
            1 => "Connect 1 client & finish".to_string(),
            n => format!("Connect {n} clients & finish"),
        };
        body.push(mark(cursor == action_start + 1).add(
            if cursor == action_start + 1 {
                Ink::Bold
            } else {
                Ink::Dim
            },
            clip(&secondary_label, inner.saturating_sub(4)),
        ));
    }

    Frame {
        badge,
        place: "Set up · 2 of 2",
        body,
        footer: if detected_indices.is_empty() {
            "↑↓ move   ↵ confirm   Esc back"
        } else {
            "↑↓ move   Space toggle   ↵ confirm   Esc back"
        },
        cursor: None,
    }
}

fn ready_headline(applied: &Applied) -> String {
    let mut parts = Vec::new();
    if applied.facts.sessions > 0 {
        parts.push(format!(
            "{} {}",
            number(applied.facts.sessions),
            if applied.facts.sessions == 1 {
                "session"
            } else {
                "sessions"
            }
        ));
    }
    if applied.facts.secrets > 0 {
        parts.push(format!(
            "{} {} masked",
            number(applied.facts.secrets),
            if applied.facts.secrets == 1 {
                "secret"
            } else {
                "secrets"
            }
        ));
    }
    if let Some(saved) = dollars(applied.facts.cache_saved_usd) {
        parts.push(format!("~{saved} cache saved"));
    }
    if parts.is_empty() {
        match applied.mode {
            ArchiveMode::Local => "Local archive ready".into(),
            ArchiveMode::Team => format!(
                "Connected to team server as @{}",
                applied.team_actor.as_deref().unwrap_or("member")
            ),
        }
    } else {
        format!("Ready · {}", parts.join(" · "))
    }
}

fn connect_selected_clients(
    ctx: &SetupContext<'_>,
    applied: &Applied,
    home: &Path,
    chosen: &[McpClient],
    open_browser: bool,
) -> ConnectOutcome {
    let mut connected = Vec::new();
    let mut already = Vec::new();
    let mut failed = Vec::new();

    if !chosen.is_empty() {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_string))
            .unwrap_or_else(|| "tapekeep".into());
        let config_dir_abs =
            std::path::absolute(ctx.config_dir).unwrap_or_else(|_| ctx.config_dir.to_path_buf());
        let custom_config_dir =
            (config_dir_abs != home.join(".config/tapekeep")).then_some(config_dir_abs.as_path());
        let token = if applied.read_token_saved {
            TokenSource::Saved
        } else {
            TokenSource::Env("TAPEKEEP_TOKEN".into())
        };
        for &client in chosen {
            let dest = client.config_path(home, |k| std::env::var_os(k));
            match McpEntry::new(client, &exe, &applied.url, custom_config_dir, &token)
                .and_then(|entry| entry.write(&dest))
            {
                Ok(Written::Updated { .. }) => {
                    if dest != client.config_path(home, |_| None) {
                        let _ = mcp_config::remember_config(ctx.state_dir, client, &dest);
                    }
                    connected.push(client);
                }
                Ok(Written::Unchanged) => {
                    already.push(client);
                }
                Err(e) => {
                    failed.push((client, e.message));
                }
            }
        }
    }

    let opened_browser = open_browser && open::show_in_browser(&applied.console_url);
    ConnectOutcome {
        connected,
        already,
        failed,
        opened_browser,
    }
}

// Permanent post-TUI summary --------------------------------------------------

fn print_summary(
    applied: &Applied,
    outcome: &ConnectOutcome,
    path_hint: Option<&str>,
    home: &Path,
) {
    let lines = format_summary(applied, outcome, path_hint, home);
    for line in lines {
        println!("{line}");
    }
}

fn format_summary(
    applied: &Applied,
    outcome: &ConnectOutcome,
    path_hint: Option<&str>,
    home: &Path,
) -> Vec<String> {
    let mut out = Vec::new();
    let mode_label = match applied.mode {
        ArchiveMode::Local => "local archive",
        ArchiveMode::Team => "team server",
    };
    out.push(String::new());
    out.push(format!(
        "  {} {}",
        inline_good(),
        inline_bold(&format!("Tapekeep is ready ({mode_label})"))
    ));
    out.push(String::new());

    let browser_note = if outcome.opened_browser {
        "  (opened in browser)"
    } else {
        ""
    };
    out.push(format!(
        "    {}  {}{}",
        inline_quiet(&pad("Console", 12)),
        applied.console_url,
        inline_quiet(browser_note),
    ));

    if let Some(db) = &applied.db_path {
        out.push(format!(
            "    {}  {}",
            inline_quiet(&pad("Archive", 12)),
            in_home(db, home)
        ));
    }

    let rec_line = match applied.recorder {
        Recorder::Service => {
            if applied.stops_at_logout {
                "Recording in the background (user service; stops on logout unless linger is enabled)".into()
            } else {
                "Recording in the background (user service)".into()
            }
        }
        Recorder::Detached(pid) => {
            format!("Recording in the background (pid {pid})")
        }
        Recorder::Elsewhere => "Recording in the background (existing recorder)".into(),
        Recorder::Nobody if applied.is_once => {
            "One-time import only (server stays up until `tapekeep down`)".into()
        }
        Recorder::Nobody => "Not recording automatically (run `tapekeep watch`)".into(),
    };
    out.push(format!(
        "    {}  {rec_line}",
        inline_quiet(&pad("Recording", 12))
    ));

    if applied.facts.sessions > 0 || applied.facts.secrets > 0 {
        let mut stats = Vec::new();
        if applied.facts.sessions > 0 {
            stats.push(format!(
                "{} {}",
                number(applied.facts.sessions),
                if applied.facts.sessions == 1 {
                    "session"
                } else {
                    "sessions"
                }
            ));
        }
        if applied.facts.secrets > 0 {
            stats.push(format!(
                "{} {} masked",
                number(applied.facts.secrets),
                if applied.facts.secrets == 1 {
                    "secret"
                } else {
                    "secrets"
                }
            ));
        }
        if let Some(saved) = dollars(applied.facts.cache_saved_usd) {
            stats.push(format!("~{saved} cache saved"));
        }
        out.push(format!(
            "    {}  {}",
            inline_quiet(&pad("Imported", 12)),
            stats.join(" · ")
        ));
    }

    if !outcome.connected.is_empty() {
        let names: Vec<&str> = outcome.connected.iter().map(|c| c.display_name()).collect();
        out.push(format!(
            "    {}  Connected {} (restart to load MCP tools)",
            inline_quiet(&pad("MCP tools", 12)),
            names.join(", ")
        ));
    } else if !outcome.already.is_empty() {
        let names: Vec<&str> = outcome.already.iter().map(|c| c.display_name()).collect();
        out.push(format!(
            "    {}  Already connected: {}",
            inline_quiet(&pad("MCP tools", 12)),
            names.join(", ")
        ));
    }

    for (client, err) in &outcome.failed {
        out.push(format!(
            "    {} {} could not be updated: {err}",
            inline_warn(),
            client.display_name()
        ));
        out.push(format!(
            "      By hand: tapekeep mcp config --client {} --write",
            client_slug(*client)
        ));
    }

    if let Some(generated) = &applied.generated_sign_in {
        out.push(String::new());
        out.push(format!(
            "  {}",
            inline_bold("Local dashboard login (shown once, save it now):")
        ));
        out.push(format!("    handle   : {}", generated.handle));
        out.push(format!("    password : {}", generated.password));
        out.push(format!(
            "    (Reset anytime via: {})",
            generated.reset_command
        ));
    } else if let Some(handle) = &applied.own_password_handle {
        out.push(String::new());
        out.push(format!("  Saved login for {handle}."));
    }

    for w in &applied.warnings {
        out.push(format!("  {} {w}", inline_warn()));
    }

    out.push(String::new());
    if let Some(word) = &applied.search_suggestion {
        out.push(format!(
            "    {}  tapekeep search {word}",
            inline_quiet(&pad("Try", 12))
        ));
    }
    out.push(format!(
        "    {}  tapekeep setup   ·   tapekeep down   ·   tapekeep status",
        inline_quiet(&pad("Commands", 12))
    ));
    if let Some(dir) = path_hint
        && !dir.is_empty()
    {
        out.push(String::new());
        out.push("  To type just tapekeep in this window, run this first:".into());
        out.push(format!("    export PATH=\"{dir}:$PATH\""));
    }
    out.push(String::new());
    out
}

// Helpers ---------------------------------------------------------------------

fn client_slug(client: McpClient) -> &'static str {
    match client {
        McpClient::ClaudeCode => "claude-code",
        McpClient::Codex => "codex",
        McpClient::Cursor => "cursor",
        McpClient::OpenCode => "opencode",
        McpClient::GeminiCli => "gemini-cli",
        McpClient::Antigravity => "antigravity",
    }
}

fn is_loopback_url(raw: &str) -> bool {
    url::Url::parse(raw.trim()).ok().is_some_and(|u| {
        matches!(
            u.host_str(),
            Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
        )
    })
}

fn in_home(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rel) if rel.as_os_str().is_empty() => "~".into(),
        Ok(rel) => format!("~/{}", rel.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::ROWS;

    fn sample_survey() -> Survey {
        let home = PathBuf::from("/home/ada");
        Survey {
            existing_cfg: crate::ClientConfig::default(),
            db_path: home.join(".local/state/tapekeep/local-archive.db"),
            db_exists: false,
            home: home.clone(),
            default_handle: "ada".into(),
            total_logs: 142,
            tools: vec![
                ("Claude Code", 84),
                ("Codex CLI", 41),
                ("Cursor", 12),
                ("OpenCode", 5),
            ],
            expiring_claude: 7,
            extra_claude_folders: vec![home.join(".claude-work"), home.join(".claude-personal")],
            suggested_port: 7620,
            port_note: Some("free".into()),
            clients: vec![
                ClientProbe {
                    client: McpClient::ClaudeCode,
                    display_path: "~/.claude.json".into(),
                    detected: true,
                    already_connected: false,
                },
                ClientProbe {
                    client: McpClient::Codex,
                    display_path: "~/.codex/config.toml".into(),
                    detected: true,
                    already_connected: true,
                },
                ClientProbe {
                    client: McpClient::Cursor,
                    display_path: "~/.cursor/mcp.json".into(),
                    detected: true,
                    already_connected: false,
                },
            ],
        }
    }

    fn sample_applied() -> Applied {
        Applied {
            mode: ArchiveMode::Local,
            url: "http://127.0.0.1:7620".into(),
            console_url: "http://127.0.0.1:7620/sessions".into(),
            db_path: Some(PathBuf::from(
                "/home/ada/.local/state/tapekeep/local-archive.db",
            )),
            read_token_saved: true,
            recorder: Recorder::Service,
            is_once: false,
            stops_at_logout: false,
            facts: FactsSnapshot {
                sessions: 142,
                secrets: 23,
                cache_saved_usd: 1842.5,
                words_to_try: vec!["mangrove".into()],
            },
            own_password_handle: None,
            generated_sign_in: Some(crate::GeneratedSignIn {
                handle: "ada".into(),
                password: "tk-TESTPASS1-TESTPASS2".into(),
                reset_command:
                    "tapekeepd --db local-archive.db reset-password --handle ada --password '<new>'"
                        .into(),
            }),
            team_actor: None,
            search_suggestion: Some("mangrove".into()),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn every_wizard_frame_fits_all_standard_terminal_sizes() {
        let survey = sample_survey();
        let plan = Plan::from_survey(&survey, &SetupOptions::default(), None, None);
        let fields = review_fields(&plan);
        let applied = sample_applied();
        let progress = Arc::new(Mutex::new(ApplyProgress::new(ArchiveMode::Local, true)));
        let facts = Arc::new(Mutex::new(Facts::default()));
        let detected = vec![0, 1, 2];
        let mut selected = BTreeSet::new();
        selected.insert(0);

        let sizes = [
            Size { cols: 60, rows: 16 },
            Size { cols: 80, rows: 24 },
            Size {
                cols: 100,
                rows: 30,
            },
            Size {
                cols: 120,
                rows: 40,
            },
            Size {
                cols: 160,
                rows: 19,
            },
        ];
        for size in sizes {
            for frame in [
                view_survey(size, "installed, signature verified", '⠋'),
                view_review(
                    size,
                    "installed, signature verified",
                    &survey,
                    &plan,
                    &fields,
                    0,
                    false,
                    false,
                ),
                view_apply(
                    size,
                    "installed, signature verified",
                    '⠹',
                    &progress,
                    &facts,
                ),
                view_connect(
                    size,
                    "installed, signature verified",
                    &applied,
                    &survey.clients,
                    &detected,
                    &selected,
                    0,
                    3,
                    true,
                    1,
                ),
            ] {
                let rows = frame.rows(size);
                assert_eq!(rows.len(), ROWS, "size={size:?}");
                for row in rows {
                    assert!(
                        row.width() <= size.cols,
                        "overflow on {size:?}: {}",
                        row.text()
                    );
                }
            }
        }
    }

    #[test]
    fn review_and_connect_frames_never_leak_passwords_or_tokens() {
        let survey = sample_survey();
        let mut plan = Plan::from_survey(&survey, &SetupOptions::default(), None, None);
        plan.password = PasswordMode::Custom("super-secret-password-99".into());
        plan.team_ingest_token = "tk_ing_supersecret123456".into();
        plan.team_read_token = "tk_rd_supersecret654321".into();

        for mode in [ArchiveMode::Local, ArchiveMode::Team] {
            plan.mode = mode;
            let fields = review_fields(&plan);
            let frame = view_review(
                Size { cols: 88, rows: 24 },
                "",
                &survey,
                &plan,
                &fields,
                0,
                false,
                true,
            );
            let joined: String = frame
                .rows(Size { cols: 88, rows: 24 })
                .into_iter()
                .map(|r| r.text())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!joined.contains("super-secret-password-99"), "{joined}");
            assert!(!joined.contains("tk_ing_supersecret123456"), "{joined}");
            assert!(!joined.contains("tk_rd_supersecret654321"), "{joined}");
        }
    }

    #[test]
    fn summary_contains_login_recording_and_connected_clients() {
        let applied = sample_applied();
        let outcome = ConnectOutcome {
            connected: vec![McpClient::ClaudeCode],
            already: vec![McpClient::Codex],
            failed: Vec::new(),
            opened_browser: true,
        };
        let text = format_summary(
            &applied,
            &outcome,
            Some("/home/ada/.local/bin"),
            Path::new("/home/ada"),
        )
        .join("\n");
        assert!(text.contains("http://127.0.0.1:7620/sessions"), "{text}");
        assert!(text.contains("Recording in the background"), "{text}");
        assert!(text.contains("handle   : ada"), "{text}");
        assert!(text.contains("password : tk-TESTPASS1-TESTPASS2"), "{text}");
        assert!(text.contains("Connected Claude Code"), "{text}");
        assert!(text.contains("tapekeep search mangrove"), "{text}");
        assert!(
            text.contains("export PATH=\"/home/ada/.local/bin:$PATH\""),
            "{text}"
        );
    }

    #[test]
    fn connect_screen_handles_all_six_clients_inside_12_body_rows() {
        let home = PathBuf::from("/home/ada");
        let clients: Vec<ClientProbe> = CLIENTS
            .into_iter()
            .map(|client| ClientProbe {
                client,
                display_path: in_home(&client.config_path(&home, |_| None), &home),
                detected: true,
                already_connected: false,
            })
            .collect();
        let detected: Vec<usize> = (0..clients.len()).collect();
        let applied = sample_applied();
        let frame = view_connect(
            Size { cols: 80, rows: 24 },
            "",
            &applied,
            &clients,
            &detected,
            &BTreeSet::new(),
            2,
            5,
            true,
            0,
        );
        assert!(frame.body.len() <= BODY, "body rows: {}", frame.body.len());
        let rows = frame.rows(Size { cols: 80, rows: 24 });
        assert_eq!(rows.len(), ROWS);
    }
}
