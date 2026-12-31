use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use chrono::Utc;
use clap::{Parser, Subcommand};
use tapekeep_auth::{
    AuthRateLimiter, HashParams, McpSessionSigner, OperatorRole, PasswordHasher, TokenScope,
    hash_password_sync, mint_scoped_token,
};
use tapekeep_schema::{DEFAULT_WORKSPACE_ID, PROTOCOL_VERSION, Visibility, new_ulid};
use tapekeep_server::own_server::{Connection, OnlyServer, prove_in};
use tapekeep_server::{
    AppState, build_router, check_trusted_proxies, current_binary_sha256, is_https,
    seed_demo_archive, tokens_css::render_tokens_css,
};
use tapekeep_store::{
    ArchiveStore, CallerContext, OperatorRecord, PostgresStore, SqliteStore, TeamRecord,
    TokenSummary,
};
use tokio::net::TcpListener;

const SERVER_HELP_TEMPLATE: &str = "\
{about-with-newline}
{usage-heading} {usage}

Run:
  serve           Start the archive HTTP server, web console, and /mcp endpoint
  init            Initialize the archive database with the first owner and team
  demo            Run an ephemeral seeded demo archive on loopback

Users & Tokens:
  user            Add, disable, or enable console operators
  token           Mint, list, or revoke least-privilege bearer tokens
  reset-password  Reset an operator password and revoke active browser sessions

Maintenance:
  check           Verify database schema and connectivity
  doctor          Print secret-redacted server and storage diagnostics
  backup          Create a WAL-consistent mode-0600 SQLite backup
  restore         Verify and atomically restore a SQLite backup
  compact         Re-compress raw trace blobs and vacuum storage
  update          Install the newest signed Tapekeep release
  help            Print this message or the help of the given subcommand(s)

Options:
{options}{after-help}
";

#[derive(Parser)]
#[command(
    name = "tapekeepd",
    version,
    about = "Tapekeep shared archive daemon, VPC console, and optional read-only MCP server",
    help_template = SERVER_HELP_TEMPLATE
)]
struct Cli {
    #[arg(
        long,
        default_value = "tapekeepd.db",
        global = true,
        help = "Path to the SQLite WAL archive database"
    )]
    db: PathBuf,

    #[arg(
        long,
        global = true,
        help = "PostgreSQL connection URL (overrides --db for team VPC deployments)"
    )]
    postgres_url: Option<String>,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Start the Tapekeep archive HTTP server, web console, and MCP endpoint")]
    Serve {
        #[arg(
            long,
            default_value = "127.0.0.1:7620",
            help = "Socket address to bind (default loopback 127.0.0.1:7620)"
        )]
        listen: SocketAddr,
        #[arg(
            long,
            help = "Set Secure attribute on session cookies (always on with an https:// --public-url)"
        )]
        secure_cookies: bool,
        #[arg(
            long,
            value_delimiter = ',',
            help = "Comma-separated trusted reverse-proxy IPs or CIDRs allowed to supply X-Forwarded-For"
        )]
        trusted_proxies: Vec<String>,
        #[arg(
            long,
            help = "Canonical external HTTPS base URL when served behind a reverse proxy. With https://, browsers send the sign-in cookie only over HTTPS"
        )]
        public_url: Option<String>,
    },
    #[command(about = "Initialize the archive database with the first owner operator and team")]
    Init {
        #[arg(long, help = "Owner operator handle (lowercase a-z, 0-9, ., _, -)")]
        handle: String,
        #[arg(
            long,
            env = "TAPEKEEP_INIT_PASSWORD",
            hide_env_values = true,
            help = "Owner console password (also reads TAPEKEEP_INIT_PASSWORD)"
        )]
        password: String,
        #[arg(long, default_value = "engineering", help = "Initial team slug")]
        team: String,
    },
    #[command(about = "Add or disable console operators")]
    User {
        #[command(subcommand)]
        action: UserAction,
    },
    #[command(
        about = "Reset an operator password over SSH and atomically revoke all existing browser sessions"
    )]
    ResetPassword {
        #[arg(long, help = "Operator handle to reset")]
        handle: String,
        #[arg(
            long,
            env = "TAPEKEEP_NEW_PASSWORD",
            hide_env_values = true,
            help = "New console password (also reads TAPEKEEP_NEW_PASSWORD)"
        )]
        password: String,
    },
    #[command(about = "Mint, list or revoke least-privilege scoped bearer tokens")]
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
    #[command(about = "Verify database schema and connectivity")]
    Check,
    #[command(
        about = "Run an ephemeral seeded demo archive on loopback (cleaned up automatically on exit)"
    )]
    Demo {
        #[arg(
            long,
            default_value = "127.0.0.1:7620",
            help = "Loopback listen address"
        )]
        listen: SocketAddr,
    },
    #[command(about = "Print secret-redacted server and storage diagnostics")]
    Doctor {
        #[arg(long, help = "Print a full paste-ready redacted diagnostic bundle")]
        bundle: bool,
        #[arg(long, help = "Write diagnostics report to a file instead of stdout")]
        out: Option<PathBuf>,
    },
    #[command(
        about = "Create a WAL-consistent mode-0600 SQLite backup snapshot",
        long_about = "Create a WAL-consistent mode-0600 SQLite backup snapshot.\n\nA backup copies the entire archive database, including operator password hashes and token hashes and prefixes. Store it like a private database dump."
    )]
    Backup {
        #[arg(help = "Destination backup file path")]
        dest: PathBuf,
    },
    #[command(about = "Verify and atomically restore a SQLite backup snapshot")]
    Restore {
        #[arg(help = "Source backup file path to restore")]
        src: PathBuf,
    },
    #[command(
        about = "Re-compress legacy raw trace blobs with the v1 zstd dictionary and optimize/vacuum archive storage"
    )]
    Compact {
        #[arg(long, help = "Emit machine-readable JSON summary")]
        json: bool,
    },
    #[command(about = "Install the newest signed Tapekeep release via the sibling `tapekeep` CLI")]
    Update {
        #[arg(long, help = "Only say whether there is a newer version")]
        check: bool,
        #[arg(
            long,
            value_name = "on|off",
            conflicts_with = "check",
            value_parser = ["on", "off"],
            help = "Let the background service look once a day and update by itself (default: off)"
        )]
        auto: Option<String>,
        #[arg(long, help = "Emit machine-readable JSON output")]
        json: bool,
    },
}

#[derive(Subcommand)]
enum UserAction {
    #[command(about = "Create a new console operator account")]
    Add {
        #[arg(long, help = "Operator handle")]
        handle: String,
        #[arg(
            long,
            default_value = "member",
            help = "Role: owner, admin, member, or auditor"
        )]
        role: String,
        #[arg(
            long,
            env = "TAPEKEEP_NEW_PASSWORD",
            hide_env_values = true,
            help = "Initial console password (also reads TAPEKEEP_NEW_PASSWORD)"
        )]
        password: String,
        #[arg(long, default_value = "engineering", help = "Team slug")]
        team: String,
        #[arg(long, help = "Create the team if it does not exist yet")]
        create_team: bool,
    },
    #[command(about = "Disable a person: sign out their login and revoke all their tokens")]
    Disable {
        #[arg(long, help = "Handle of the person to disable")]
        handle: String,
        #[arg(
            long,
            help = "Also revoke the tokens this person made under other names"
        )]
        and_tokens_they_made: bool,
        #[arg(
            long,
            help = "Team slug, needed if the name exists in more than one team"
        )]
        team: Option<String>,
    },
    #[command(about = "Undo a disable: the login works again, old tokens stay revoked")]
    Enable {
        #[arg(long, help = "Handle of the person to enable")]
        handle: String,
        #[arg(
            long,
            help = "Team slug, needed if the name exists in more than one team"
        )]
        team: Option<String>,
    },
}

#[derive(Subcommand)]
enum TokenAction {
    #[command(about = "Mint a scoped bearer token (ingest, read, mcp_read, export, or admin)")]
    Mint {
        #[arg(
            long,
            help = "Origin developer handle attributed to this token (default: the owner's)"
        )]
        handle: Option<String>,
        #[arg(
            long,
            default_value = "ingest",
            help = "What the token may do. ingest: only send sessions. read: read all sessions the person may see; mcp_read and export allow the same and only say what the token is for. admin: read, and for an owner or admin also make and revoke tokens"
        )]
        scope: String,
        #[arg(long, default_value = "engineering", help = "Team slug")]
        team: String,
        #[arg(long, help = "Create the team if it does not exist yet")]
        create_team: bool,
        #[arg(
            long,
            help = "Optional allowed repository slug restriction (repeatable)"
        )]
        repo: Vec<String>,
    },
    #[command(about = "List tokens with their IDs, newest first (never the secrets)")]
    List {
        #[arg(long, help = "Only this person's tokens")]
        handle: Option<String>,
    },
    #[command(about = "Revoke an existing bearer token immediately by token ID")]
    Revoke {
        #[arg(long, help = "Token ID to revoke (see `tapekeepd token list`)")]
        id: String,
    },
}

async fn open_store(
    db: &Path,
    postgres_url: Option<&str>,
) -> Result<(Arc<dyn ArchiveStore>, String)> {
    if let Some(url) = postgres_url {
        let pg = PostgresStore::connect(url).await?;
        Ok((Arc::new(pg), "postgresql".into()))
    } else {
        let sq = SqliteStore::open(db)?;
        Ok((Arc::new(sq), "sqlite-wal".into()))
    }
}

fn ssh_system_actor() -> CallerContext {
    CallerContext {
        workspace_id: DEFAULT_WORKSPACE_ID.into(),
        actor_type: "system".into(),
        actor_id: "ssh-cli".into(),
        actor_handle: "ssh-admin".into(),
        role: OperatorRole::Owner,
        team_ids: vec![],
        token_id: None,
        token_scope: None,
        allowed_repos: None,
    }
}

fn known_team<'a>(teams: &'a [TeamRecord], slug: Option<&str>) -> anyhow::Result<Option<&'a str>> {
    let Some(slug) = slug else { return Ok(None) };
    if let Some(found) = teams.iter().find(|t| t.slug == slug) {
        return Ok(Some(&found.team_id));
    }
    let known: Vec<&str> = teams.iter().map(|t| t.slug.as_str()).collect();
    bail!("there is no team '{slug}', only: {}", known.join(", "))
}

async fn team_for(store: &dyn ArchiveStore, slug: &str, may_create: bool) -> Result<TeamRecord> {
    let teams = store.list_teams().await?;
    // why: `ensure_team` reads the name this way too
    let slug = slug.trim().to_ascii_lowercase();
    if may_create || teams.iter().any(|t| t.slug == slug) {
        return Ok(store.ensure_team(&slug, &slug, Visibility::Team).await?);
    }
    if teams.is_empty() {
        bail!("there is no team yet. Run `tapekeepd init` first, or add --create-team");
    }
    let known: Vec<&str> = teams.iter().map(|t| t.slug.as_str()).collect();
    bail!(
        "there is no team '{slug}', only: {}. Nothing was created. Name one of them with --team, or add --create-team for a new team",
        known.join(", ")
    )
}

fn first_owner(people: &[OperatorRecord]) -> Option<&OperatorRecord> {
    let owners = people
        .iter()
        .filter(|p| p.role == OperatorRole::Owner && p.disabled_at.is_none());
    owners.min_by_key(|p| &p.created_at).or(people.first())
}

fn print_tokens(tokens: &[TokenSummary], teams: &[TeamRecord]) {
    println!(
        "{:<28}{:<18}{:<16}{:<10}{:<9}CREATED",
        "TOKEN ID", "HANDLE", "TEAM", "SCOPE", "STATE"
    );
    let now = Utc::now().to_rfc3339();
    for t in tokens {
        let team = teams.iter().find(|x| x.team_id == t.team_id);
        let state = if t.revoked_at.is_some() {
            "revoked"
        } else if t.expires_at.as_ref().is_some_and(|e| *e <= now) {
            "expired"
        } else {
            "active"
        };
        println!(
            "{:<28}{:<18}{:<16}{:<10}{state:<9}{}",
            t.token_id,
            t.actor_handle,
            team.map_or("-", |x| x.slug.as_str()),
            t.scope.as_str(),
            t.created_at.get(..16).unwrap_or(&t.created_at),
        );
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if raw_args.len() == 3
        && raw_args[1] == "help"
        && (raw_args[2] == "--all" || raw_args[2] == "-a")
    {
        let mut cmd = <Cli as clap::CommandFactory>::command();
        print!("{}", cmd.render_long_help());
        return Ok(());
    }

    let cli = Cli::parse();

    if let Command::Update { check, auto, json } = cli.cmd {
        return run_server_update(check, auto.as_deref(), json);
    }

    if let Command::Restore { src } = cli.cmd {
        if cli.postgres_url.is_some() {
            bail!(
                "`tapekeepd restore` applies to local SQLite WAL databases; use pg_restore for PostgreSQL"
            );
        }
        // why: a running server would go on writing to the replaced file, and those chats would be lost
        let _only = if cli.db.exists() {
            Some(OnlyServer::of(&cli.db).await?)
        } else {
            None
        };
        let prev = SqliteStore::restore_from(&cli.db, &src)?;
        println!(
            "Restored SQLite archive {} from {}.",
            cli.db.display(),
            src.display()
        );
        if let Some(p) = prev {
            println!("Previous database preserved at {}.", p.display());
        }
        return Ok(());
    }

    if let Command::Demo { listen } = cli.cmd {
        if !listen.ip().is_loopback() {
            bail!("refusing to bind `tapekeepd demo` on non-loopback address '{listen}'");
        }
        let demo_dir = std::env::temp_dir().join(format!("tapekeep-demo-{}", new_ulid()));
        std::fs::create_dir_all(&demo_dir)?;
        let demo_db = demo_dir.join("demo.db");
        let sq = SqliteStore::open(&demo_db)?;
        let store: Arc<dyn ArchiveStore> = Arc::new(sq);
        let demo_pw = format!("demo-{}", &new_ulid()[..12]);
        let api_tok = seed_demo_archive(&store, "demo", &demo_pw).await?;
        let state = AppState {
            store,
            hasher: PasswordHasher::default_production(),
            rate_limiter: AuthRateLimiter::default_production(),
            mcp_signer: McpSessionSigner::random(),
            backend_label: "sqlite-wal-demo".into(),
            binary_sha256: current_binary_sha256(),
            secure_cookies: false,
            tokens_css: render_tokens_css(),
            trusted_proxies: Vec::new(),
            public_url: None,
            mcp_oauth: Default::default(),
        };
        let live = Arc::clone(&state.store);
        let app = build_router(state);
        let listener = TcpListener::bind(listen).await?;
        let bound = listener.local_addr()?;
        println!("The Tapekeep demo is running with sample sessions.\n");
        println!("  Open      http://{bound}/sessions");
        println!("  Username  demo");
        println!("  Password  {demo_pw}\n");
        println!("Ctrl+C stops the demo and deletes its data.\n");
        println!("For scripts and MCP clients:");
        println!("  Token     {api_tok}");
        println!("  API       http://{bound}/v1/openapi.json");
        let res = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal(live))
        .await;
        let _ = std::fs::remove_dir_all(&demo_dir);
        res?;
        return Ok(());
    }

    // why: opening a missing file creates an empty archive, so a mistyped path would look healthy
    if cli.postgres_url.is_none()
        && !matches!(cli.cmd, Command::Init { .. } | Command::Serve { .. })
        && std::fs::metadata(&cli.db).map_or(true, |m| m.len() == 0)
    {
        bail!(
            "there is no archive at {}. Check the path after --db, or create one there: `init --handle <name>` with the same --db.",
            cli.db.display()
        );
    }

    if let Command::Serve {
        trusted_proxies, ..
    } = &cli.cmd
    {
        check_trusted_proxies(trusted_proxies).map_err(anyhow::Error::msg)?;
    }

    let is_local_server = cli.postgres_url.is_none() && matches!(cli.cmd, Command::Serve { .. });
    // why: an archive opened before the lock could be the old one that a restore is just replacing
    let mut only = if is_local_server && cli.db.exists() {
        Some(OnlyServer::of(&cli.db).await?)
    } else {
        None
    };
    let (store, backend_label) = open_store(&cli.db, cli.postgres_url.as_deref()).await?;
    // why: the lock lies beside the archive, so a new archive has to be made first
    if is_local_server && only.is_none() {
        only = Some(OnlyServer::of(&cli.db).await?);
    }

    match cli.cmd {
        Command::Serve {
            listen,
            secure_cookies,
            trusted_proxies,
            public_url,
        } => {
            let stopped = store.revoke_tokens_made_in_other_names().await?;
            if !stopped.is_empty() {
                eprintln!(
                    "tapekeepd: revoked {} token(s) made in someone else's name by an admin or with an admin token, because they could open that person's private sessions. An owner, or `tapekeepd token mint` on this server, can make new ones:",
                    stopped.len()
                );
                for t in &stopped {
                    eprintln!(
                        "  {}  @{}  {}",
                        t.token_id,
                        t.actor_handle,
                        t.scope.as_str()
                    );
                }
            }
            let state = AppState {
                store,
                hasher: PasswordHasher::default_production(),
                rate_limiter: AuthRateLimiter::default_production(),
                mcp_signer: McpSessionSigner::random(),
                backend_label: backend_label.clone(),
                binary_sha256: current_binary_sha256(),
                secure_cookies: secure_cookies || public_url.as_deref().is_some_and(is_https),
                tokens_css: render_tokens_css(),
                trusted_proxies,
                public_url,
                mcp_oauth: Default::default(),
            };
            let live = Arc::clone(&state.store);
            let app = build_router(state);
            let listener = TcpListener::bind(listen).await?;
            let app = match &mut only {
                Some(only) => {
                    only.listens_on(listener.local_addr()?);
                    only.prove_in(app)
                }
                None => prove_in(app, None),
            };
            eprintln!(
                "tapekeepd listening on http://{listen} (backend={backend_label}, pid={})",
                std::process::id()
            );
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<Connection>(),
            )
            .with_graceful_shutdown(shutdown_signal(live))
            .await?;
        }
        Command::Init {
            handle,
            password,
            team,
        } => {
            let tm = store.ensure_team(&team, &team, Visibility::Team).await?;
            let phc = hash_password_sync(password, HashParams::default())?;
            let op = store
                .create_operator(&handle, &phc, OperatorRole::Owner, &tm.team_id)
                .await?;
            println!(
                "Initialized team '{}' ({}) and owner operator '{}' ({}).",
                tm.slug, tm.team_id, op.handle, op.operator_id
            );
        }
        Command::User { action } => match action {
            UserAction::Add {
                handle,
                role,
                password,
                team,
                create_team,
            } => {
                let role_enum = OperatorRole::parse_str(&role)
                    .ok_or_else(|| anyhow::anyhow!("invalid role '{role}'"))?;
                let tm = team_for(store.as_ref(), &team, create_team).await?;
                let phc = hash_password_sync(password, HashParams::default())?;
                let op = store
                    .create_operator(&handle, &phc, role_enum, &tm.team_id)
                    .await?;
                println!(
                    "Created operator '{}' (role={}, team={}).",
                    op.handle, role, tm.slug
                );
            }
            UserAction::Disable {
                handle,
                and_tokens_they_made,
                team,
            } => {
                let teams = store.list_teams().await?;
                let team_id = known_team(&teams, team.as_deref())?;
                let in_team = team
                    .as_ref()
                    .map(|t| format!(" --team {t}"))
                    .unwrap_or_default();
                let done = store
                    .disable_operator(&handle, team_id, and_tokens_they_made, &ssh_system_actor())
                    .await?;
                let login = if done.had_login {
                    "The login is disabled and signed out"
                } else {
                    "There was no login"
                };
                println!(
                    "Disabled '{handle}'. {login}; {} token(s) revoked.",
                    done.tokens_revoked
                );
                if !done.same_name_in.is_empty() {
                    println!(
                        "The name '{handle}' also exists in: {}. Nothing was changed there. If that is the same person, run this again with that --team.",
                        done.same_name_in.join(", ")
                    );
                }
                if !done.made_for_others.is_empty() {
                    let count = done.made_for_others.len();
                    if and_tokens_they_made {
                        println!("Also revoked {count} token(s) they made under other names:\n");
                    } else {
                        println!(
                            "\nWARNING: '{handle}' also made {count} token(s) under other names, and these STILL WORK:\n"
                        );
                    }
                    print_tokens(&done.made_for_others, &teams);
                    if !and_tokens_they_made {
                        println!(
                            "\nIf '{handle}' may have kept a copy, revoke them. The people using them then need new ones.\n  one:  tapekeepd token revoke --id <TOKEN ID>\n  all:  tapekeepd user disable --handle {handle}{in_team} --and-tokens-they-made\nAdd the same --db or --postgres-url you used here."
                        );
                    }
                }
                println!(
                    "\nWas that the wrong person? This undoes it, but their old tokens stay revoked:\n  tapekeepd user enable --handle {handle}{in_team}"
                );
            }
            UserAction::Enable { handle, team } => {
                let teams = store.list_teams().await?;
                let team_id = known_team(&teams, team.as_deref())?;
                let done = store
                    .enable_operator(&handle, team_id, &ssh_system_actor())
                    .await?;
                let login = if done.has_login {
                    "The login works again, with the same password"
                } else {
                    "They can have tokens again"
                };
                let slug = teams
                    .iter()
                    .find(|t| done.team_ids.contains(&t.team_id))
                    .map_or("TEAM", |t| t.slug.as_str());
                println!(
                    "Enabled '{handle}'. {login}. Their old tokens stay revoked; these make new ones, for uploads and for search:\n  tapekeepd token mint --handle {handle} --team {slug} --scope ingest\n  tapekeepd token mint --handle {handle} --team {slug} --scope read"
                );
            }
        },
        Command::ResetPassword { handle, password } => {
            let phc = hash_password_sync(password, HashParams::default())?;
            store
                .reset_operator_password(&handle, &phc, &ssh_system_actor())
                .await?;
            println!(
                "Password reset for '{}' complete; all prior browser sessions revoked.",
                handle
            );
        }
        Command::Token { action } => match action {
            TokenAction::Mint {
                handle,
                scope,
                team,
                create_team,
                repo,
            } => {
                let scope_enum = TokenScope::parse_str(&scope)
                    .ok_or_else(|| anyhow::anyhow!("invalid scope '{scope}'"))?;
                let tm = team_for(store.as_ref(), &team, create_team).await?;
                let ops = store.list_operators(None).await?;
                let (Some(owner), Some(first)) = (ops.first(), first_owner(&ops)) else {
                    bail!("no operators exist yet: run `tapekeepd init` first");
                };
                let handle = handle.unwrap_or_else(|| first.handle.clone());
                let minted = mint_scoped_token(scope_enum);
                let allowed = if repo.is_empty() {
                    None
                } else {
                    Some(repo.as_slice())
                };
                store
                    .insert_token(
                        tapekeep_store::NewTokenParams {
                            token_id: &minted.token_id,
                            token_hash: &minted.token_hash,
                            token_prefix: &minted.prefix,
                            owner_operator_id: &owner.operator_id,
                            team_id: &tm.team_id,
                            actor_handle: &handle,
                            scope: scope_enum,
                            allowed_repos: allowed,
                            expires_at: None,
                        },
                        &ssh_system_actor(),
                    )
                    .await?;
                println!("token_id: {}", minted.token_id);
                println!("scope   : {}", scope_enum.as_str());
                println!("token   : {}", minted.plaintext);
                println!(
                    "(Secret shown once: store securely on your client with `tapekeep login`.)"
                );
            }
            TokenAction::List { handle } => {
                let teams = store.list_teams().await?;
                let mut everyone = ssh_system_actor();
                everyone.team_ids = teams.iter().map(|t| t.team_id.clone()).collect();
                let mut tokens = store.list_tokens(&everyone).await?;
                let cut = tokens.len() == 200;
                tokens.retain(|t| handle.as_ref().is_none_or(|h| *h == t.actor_handle));
                print_tokens(&tokens, &teams);
                if cut {
                    println!("(Only the newest 200 tokens on this server were looked at.)");
                }
            }
            TokenAction::Revoke { id } => {
                store.revoke_token(&id, &ssh_system_actor()).await?;
                println!("Revoked token '{id}' atomically.");
            }
        },
        Command::Check => {
            store.health_check().await?;
            println!("OK: backend={backend_label}");
        }
        Command::Doctor { bundle, out } => {
            let diag = store.diagnostics().await?;
            let report = if bundle {
                serde_json::to_string_pretty(&serde_json::json!({
                    "service": "tapekeepd",
                    "version": env!("CARGO_PKG_VERSION"),
                    "protocol_version": PROTOCOL_VERSION,
                    "os_arch": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
                    "binary_sha256_prefix": &current_binary_sha256()[..12.min(current_binary_sha256().len())],
                    "diagnostics": diag,
                }))?
            } else {
                format!(
                    "tapekeepd doctor (v{}, protocol {}, {}-{})\n\
                     Backend        : {} (schema v{}, journal={})\n\
                     Integrity      : {}\n\
                     Storage Bytes  : {}\n\
                     Sessions/Events: {} / {}\n\
                     Operators/Toks : {} / {}\n",
                    env!("CARGO_PKG_VERSION"),
                    PROTOCOL_VERSION,
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    diag.backend,
                    diag.schema_version,
                    diag.journal_mode,
                    if diag.integrity_ok { "ok" } else { "FAILED" },
                    diag.storage_bytes,
                    diag.sessions_count,
                    diag.events_count,
                    diag.operators_count,
                    diag.active_tokens_count
                )
            };
            if let Some(path) = out {
                write_private_file(&path, report.as_bytes())?;
                println!("Wrote redacted diagnostics to {}", path.display());
            } else {
                print!("{report}");
                if !report.ends_with('\n') {
                    println!();
                }
            }
        }
        Command::Backup { dest } => {
            if cli.postgres_url.is_some() {
                bail!(
                    "`tapekeepd backup` applies to local SQLite WAL databases; use pg_dump for PostgreSQL"
                );
            }
            let sq = SqliteStore::open(&cli.db)?;
            sq.backup_to(&dest)?;
            println!(
                "Created WAL-consistent mode-0600 backup at {}.",
                dest.display()
            );
        }
        Command::Compact { json } => {
            let report = store.compact().await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                let raw_saved = report
                    .raw_bytes_before
                    .saturating_sub(report.raw_bytes_after);
                let db_saved = report
                    .storage_bytes_before
                    .saturating_sub(report.storage_bytes_after);
                println!("Tapekeep archive compaction complete ({}):", report.backend);
                println!(
                    "  Rows scanned      : {} ({} recompressed to zstd dict v{})",
                    report.rows_scanned, report.rows_recompressed, report.target_dict_id
                );
                println!(
                    "  Raw blobs         : {} -> {} bytes (saved {} bytes)",
                    report.raw_bytes_before, report.raw_bytes_after, raw_saved
                );
                println!(
                    "  Database storage  : {} -> {} bytes (saved {} bytes)",
                    report.storage_bytes_before, report.storage_bytes_after, db_saved
                );
            }
        }
        Command::Demo { .. } | Command::Restore { .. } | Command::Update { .. } => {
            unreachable!()
        }
    }
    Ok(())
}

async fn shutdown_signal(store: Arc<dyn ArchiveStore>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    store.end_live_events();
}

fn resolve_sibling_tapekeep(current_exe: Option<&Path>) -> PathBuf {
    let exe_name = if cfg!(windows) {
        "tapekeep.exe"
    } else {
        "tapekeep"
    };
    if let Some(dir) = current_exe.and_then(Path::parent) {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(exe_name)
}

fn run_server_update(check: bool, auto: Option<&str>, json: bool) -> Result<()> {
    let current = std::env::current_exe().ok();
    let cli_bin = resolve_sibling_tapekeep(current.as_deref());
    let mut cmd = std::process::Command::new(&cli_bin);
    if json {
        cmd.arg("--json");
    }
    cmd.arg("update");
    if check {
        cmd.arg("--check");
    }
    if let Some(setting) = auto {
        cmd.args(["--auto", setting]);
    }
    let status = match cmd.status() {
        Ok(status) => status,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!(
                "could not find the sibling `tapekeep` binary ({}) to run signed self-update. \
                 If you installed via the official installer, run `curl -fsSL https://get.tapekeep.dev/install.sh | sh`; \
                 otherwise update via your package manager (`cargo install tapekeep-server`, Docker, Homebrew, or Scoop).",
                cli_bin.display()
            );
        }
        Err(err) => {
            bail!("failed to launch `{}` update: {err}", cli_bin.display());
        }
    };
    if !status.success() {
        #[expect(
            clippy::exit,
            reason = "preserve exact exit code from delegated tapekeep update"
        )]
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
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
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn write_private_file_sets_and_tightens_owner_only_mode() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("doctor.json");
        write_private_file(&fresh, br#"{"ok":true}"#).unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap(), br#"{"ok":true}"#);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let wider = dir.path().join("existing.json");
            std::fs::write(&wider, b"old").unwrap();
            std::fs::set_permissions(&wider, std::fs::Permissions::from_mode(0o644)).unwrap();
            write_private_file(&wider, b"new").unwrap();
            let tightened = std::fs::metadata(&wider).unwrap().permissions().mode() & 0o777;
            assert_eq!(tightened, 0o600);
            assert_eq!(std::fs::read(&wider).unwrap(), b"new");

            write_private_file(Path::new("/dev/null"), b"ignored").unwrap();
        }
    }

    #[test]
    fn backup_help_notes_password_and_token_hashes() {
        let mut cmd = Cli::command();
        let backup = cmd.find_subcommand_mut("backup").unwrap();
        let help = backup.render_long_help().to_string();
        assert!(help.contains("password hashes"));
        assert!(help.contains("token hashes"));
    }

    #[test]
    fn server_help_groups_every_visible_command_without_affecting_subcommands() {
        use std::collections::BTreeSet;

        let mut cli = Cli::command();
        let rendered = cli.render_help().to_string();
        for heading in ["Run:", "Users & Tokens:", "Maintenance:"] {
            assert!(rendered.contains(heading), "missing {heading}:\n{rendered}");
        }
        let visible: BTreeSet<&str> = cli
            .get_subcommands()
            .filter(|c| !c.is_hide_set())
            .map(clap::Command::get_name)
            .collect();
        let mut listed = BTreeSet::new();
        let mut in_group = false;
        for line in rendered.lines() {
            if matches!(line, "Run:" | "Users & Tokens:" | "Maintenance:") {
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
                    "duplicate command in server help: {name}"
                );
            }
        }
        assert!(listed.contains("update"), "server help should list update");
        assert_eq!(
            listed, visible,
            "grouped server help must stay in sync with Command"
        );

        let update_help = cli
            .find_subcommand_mut("update")
            .unwrap()
            .render_help()
            .to_string();
        assert!(update_help.contains("--check"), "{update_help}");
        assert!(!update_help.contains("Users & Tokens:"), "{update_help}");
    }

    #[test]
    fn resolve_sibling_tapekeep_prefers_binary_beside_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = dir.path().join(if cfg!(windows) {
            "tapekeepd.exe"
        } else {
            "tapekeepd"
        });
        let cli_name = if cfg!(windows) {
            "tapekeep.exe"
        } else {
            "tapekeep"
        };
        assert_eq!(
            resolve_sibling_tapekeep(Some(&daemon)),
            PathBuf::from(cli_name)
        );

        let sibling = dir.path().join(cli_name);
        std::fs::write(&sibling, b"bin").unwrap();
        assert_eq!(resolve_sibling_tapekeep(Some(&daemon)), sibling);
    }
}
