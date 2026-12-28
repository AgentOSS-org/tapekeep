mod aider;
mod amp;
mod antigravity;
mod cline;
mod cline_tasks;
mod closed;
mod codex_exit;
mod codex_old;
mod copilot;
mod copilot_events;
mod cursor;
mod database;
mod gemini;
mod goose;
mod grok;
mod grok_log;
pub mod json_lines;
mod line_log;
mod opencode;
mod otlp;
mod otlp_border;
mod otlp_bursts;
mod otlp_places;
pub mod parsers;
#[cfg(test)]
mod preview_tests;
mod proto;
pub mod safe_fs;
mod shorten;
mod undated;

pub use closed::ClosedPlace;
pub use copilot::without_terminal_codes;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tapekeep_schema::{EventRecord, HarnessKind, SessionLink, SessionUpsert, blake3_hex};
use tapekeep_spool::SourceCheckpoint;
use thiserror::Error;

use crate::codex_old::{OldLog, was_passed_over};
use crate::line_log::tail_jsonl_file;
use crate::parsers::{CodexRolloutState, parse_claude_code_line, parse_codex_line, parse_pi_line};
use crate::safe_fs::{
    closed_path_and_folder, is_left_out, open_regular_path, resolve_repo_context,
    rule_file_and_folder,
};

const SQLITE_MICRO_BATCH_LIMIT: i64 = 128;

#[derive(Debug, Error)]
pub enum HarnessError {
    #[error(transparent)]
    SafeFs(#[from] safe_fs::SafeFsError),
    #[error("sqlite read error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdapterTier {
    Tier1Verified,
    Tier2Planned,
    Tier3UnsupportedPassive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredSource {
    pub source_id: String,
    pub harness: HarnessKind,
    pub tier: AdapterTier,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub note: String,
    pub repo_slug: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryReport {
    pub sources: Vec<DiscoveredSource>,
    #[serde(default)]
    pub closed: Vec<ClosedPlace>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessLocationEntry {
    pub origin: String,
    pub path: PathBuf,
    pub exists: bool,
    #[serde(default)]
    pub is_closed: bool,
    pub source_count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessInventoryItem {
    pub harness: HarnessKind,
    pub display_name: String,
    pub tier: AdapterTier,
    pub standard_location_hint: String,
    pub locations: Vec<HarnessLocationEntry>,
    pub total_sources: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Default)]
pub struct PollOutput {
    pub sessions: Vec<SessionUpsert>,
    pub events: Vec<EventRecord>,
    pub next_checkpoint: Option<SourceCheckpoint>,
    pub more: bool,
    // why: messages still being written are left for a later read, and a one-time run must say so
    pub waiting: usize,
    pub repos: Vec<Option<String>>,
    pub outside_any_repo: bool,
    // why: a border in time can judge only what the tool itself dated
    pub undated: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldChat {
    pub path: PathBuf,
    pub session_uid: String,
    pub helper_of: Option<String>,
    // why: then `path` is the file with the rule, otherwise what may not be opened
    #[serde(default)]
    pub is_ruled_out: bool,
    // why: lists from before this was saved don't have it
    #[serde(default)]
    pub folder: Option<PathBuf>,
}

impl HeldChat {
    pub fn still_waits(&self) -> bool {
        // why: with another reason the chat is read again, so that status names the one that counts now
        match &self.folder {
            Some(folder) if self.is_ruled_out => safe_fs::is_left_out_by_rule(folder, &self.path),
            Some(folder) => safe_fs::is_left_out_as_closed(folder, &self.path),
            None => safe_fs::is_still_closed(&self.path),
        }
    }

    // why: thousands of chats can wait for one folder, and the watcher asks every time it looks
    pub fn all_still_wait(chats: &[Self]) -> bool {
        let mut asked = HashSet::new();
        let mut new = chats.iter().filter(|c| asked.insert((&c.path, &c.folder)));
        new.all(Self::still_waits)
    }
}

impl PollOutput {
    pub fn held_chats(&self) -> Vec<HeldChat> {
        let held = self.sessions.iter().filter_map(|s| {
            let slug = s.repo_slug.as_deref();
            let rule = rule_file_and_folder(slug);
            let (path, folder) = rule.or_else(|| closed_path_and_folder(slug))?;
            Some(HeldChat {
                path: path.into(),
                session_uid: s.session_uid.clone(),
                helper_of: s
                    .parent_session_uid
                    .clone()
                    .filter(|_| s.parent_link == Some(tapekeep_schema::SessionLink::SubAgent)),
                is_ruled_out: rule.is_some(),
                folder: Some(folder.into()),
            })
        });
        held.collect()
    }

    pub fn has_been_where_it_is_held(&self) -> bool {
        self.repos.iter().any(|r| is_left_out(r.as_deref()))
    }

    // why: a session that never was in an allowed repo is left out on purpose, so it is not listed
    pub fn left_allowed_repos_for(&self, allowed: &[String]) -> Option<&Option<String>> {
        let is_allowed = |r: &Option<String>| r.as_ref().is_some_and(|r| allowed.contains(r));
        let entered = self.repos.iter().find(|r| !is_allowed(r))?;
        (!is_left_out(entered.as_deref()) && self.repos.iter().any(is_allowed)).then_some(entered)
    }

    pub fn left_out_because(&self, reason: &str) -> BTreeSet<String> {
        let is_ignored = |s: &&SessionUpsert| s.repo_slug.as_deref() == Some(reason);
        let left_out = self.sessions.iter().filter(is_ignored);
        left_out.map(|s| s.session_uid.clone()).collect()
    }

    // why: afterwards `more` alone says whether to save the position and read on, also when nothing is left
    pub fn hold_back(&mut self, src: &DiscoveredSource, allowed: Option<&[String]>) {
        let found = self.events.len();
        let is_allowed =
            |repo: Option<&String>| allowed.is_none_or(|a| repo.is_some_and(|r| a.contains(r)));
        if allowed.is_some() && self.repos.iter().all(|r| is_allowed(r.as_ref())) {
            if self.outside_any_repo {
                self.sessions.clear();
                self.events.clear();
                return;
            }
            for ses in &mut self.sessions {
                // why: what was done outside any repo is not in here, so the team's default applies
                ses.visibility = None;
            }
        }
        self.sessions.retain(|s| match s.repo_slug.as_ref() {
            Some(repo) if is_left_out(Some(repo)) => false,
            repo => is_allowed(repo) && self.repos.iter().all(|r| is_allowed(r.as_ref())),
        });
        let kept: HashSet<&str> = self
            .sessions
            .iter()
            .map(|s| s.session_uid.as_str())
            .collect();
        self.events
            .retain(|e| kept.contains(e.session_uid.as_str()));
        // why: one project in a shared database must not stop the others
        self.more &= found == 0 || !self.events.is_empty() || src.is_shared_database();
    }

    pub fn began_before(&self, border: DateTime<Utc>) -> HashSet<String> {
        let sessions = self
            .sessions
            .iter()
            .filter(|s| s.started_at < border || self.undated.contains(&s.session_uid));
        let events = self.events.iter().filter(|e| e.occurred_at < border);
        sessions
            .map(|s| &s.session_uid)
            .chain(events.map(|e| &e.session_uid))
            .cloned()
            .collect()
    }

    pub fn says_something_about_whole_chats(&self) -> bool {
        !self.undated.is_empty() || self.sessions.iter().any(|s| s.title.is_some())
    }

    // why: a title or a summary of an old chat tells what was written before the border
    pub fn leave_out_older(
        &mut self,
        border: DateTime<Utc>,
        old_chats: &HashSet<String>,
    ) -> HashSet<String> {
        let mut left_out = HashSet::new();
        self.events.retain(|e| {
            let is_vague = self.undated.contains(&e.event_uid);
            let is_new =
                e.occurred_at >= border && !(is_vague && old_chats.contains(&e.session_uid));
            if !is_new {
                left_out.insert(e.session_uid.clone());
            }
            is_new
        });
        for s in &self.sessions {
            if s.parent_session_uid.is_some() && s.parent_link != Some(SessionLink::Fork) {
                left_out.remove(&s.session_uid);
            }
        }
        let mut starts: BTreeMap<&str, DateTime<Utc>> = BTreeMap::new();
        for e in &self.events {
            let start = starts.entry(&e.session_uid).or_insert(e.occurred_at);
            *start = e.occurred_at.min(*start);
        }
        self.sessions.retain_mut(|s| {
            if !old_chats.contains(&s.session_uid) {
                return true;
            }
            let Some(start) = starts.get(s.session_uid.as_str()) else {
                return false;
            };
            s.title = None;
            s.title_from_tool = false;
            s.started_at = *start;
            true
        });
        left_out
    }

    pub fn has_unknown_repo(&self) -> bool {
        self.sessions
            .iter()
            .any(|s| s.repo_slug.is_none() && s.cwd_hash.is_none())
    }

    pub fn fill_unknown_repos(&mut self, whole_file: &Self) {
        for ses in self.sessions.iter_mut().filter(|s| s.repo_slug.is_none()) {
            ses.repo_slug = whole_file
                .sessions
                .iter()
                .find(|s| s.session_uid == ses.session_uid)
                .and_then(|s| s.repo_slug.clone());
        }
    }
}

impl DiscoveredSource {
    pub fn is_shared_database(&self) -> bool {
        self.path
            .extension()
            .is_some_and(|e| e == "db" || e == "vscdb")
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub home_dir: PathBuf,
    pub claude_config_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub cursor_user_dir: Option<PathBuf>,
    pub vscode_user_dir: Option<PathBuf>,
    pub cline_sessions_dir: Option<PathBuf>,
    pub opencode_data_dir: Option<PathBuf>,
    pub kilo_data_dir: Option<PathBuf>,
    pub gemini_dir: Option<PathBuf>,
    pub pi_agent_dir: Option<PathBuf>,
    pub amp_data_dir: Option<PathBuf>,
    pub goose_data_dir: Option<PathBuf>,
    pub windsurf_dir: Option<PathBuf>,
    // why: explicit workspace roots only so repo-local adapters never crawl `/` or `$HOME`
    pub workspace_roots: Vec<PathBuf>,
    // why: additive user-configured extra folders per harness (e.g. multiple profile dirs)
    pub extra_harness_dirs: BTreeMap<HarnessKind, Vec<PathBuf>>,
}

impl DiscoveryConfig {
    pub fn add_harness_dir(&mut self, harness: HarnessKind, dir: PathBuf) {
        let entry = self.extra_harness_dirs.entry(harness).or_default();
        if !entry.contains(&dir) {
            entry.push(dir);
        }
    }

    pub fn extra_dirs_for(&self, harness: HarnessKind) -> &[PathBuf] {
        self.extra_harness_dirs
            .get(&harness)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn claude_folders(&self) -> Vec<PathBuf> {
        let mut folders: Vec<_> = self.claude_config_dir.iter().cloned().collect();
        folders.push(self.home_dir.join(".claude"));
        folders.extend_from_slice(self.extra_dirs_for(HarnessKind::ClaudeCode));
        folders
    }

    // why: such a folder can be another person's or a private account, so it is only named
    pub fn claude_folders_not_read(&self) -> Vec<PathBuf> {
        let chats =
            |folder: &PathBuf| canonical_or_clone(&resolve_subpath_or_self(folder, "projects"));
        let mut known: HashSet<_> = self.claude_folders().iter().map(chats).collect();
        let entries = std::fs::read_dir(&self.home_dir)
            .into_iter()
            .flatten()
            .flatten();
        let mut folders: Vec<_> = entries
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".claude-"))
            .map(|entry| entry.path())
            .collect();
        folders.sort();
        folders.retain(|folder| {
            let mut has_chats = false;
            collect_files_with_ext(&folder.join("projects"), "jsonl", 6, &mut |_, _| {
                has_chats = true;
            });
            has_chats && known.insert(chats(folder))
        });
        folders
    }

    pub fn from_env() -> Self {
        Self::from_variables(|name| std::env::var_os(name))
    }

    // why: a service starts without the variables that a person sets in their shell
    pub fn folders_only_the_shell_knows() -> Vec<(HarnessKind, PathBuf)> {
        Self::folders_from_variables(|name| std::env::var_os(name))
    }

    fn folders_from_variables(
        variable: impl Fn(&str) -> Option<OsString>,
    ) -> Vec<(HarnessKind, PathBuf)> {
        let here = Self::from_variables(&variable);
        let in_a_service = Self::from_variables(|name| {
            let is_known = matches!(name, "HOME" | "USERPROFILE" | "APPDATA");
            is_known.then(|| variable(name)).flatten()
        });
        let folders = |cfg: &Self| {
            [
                (HarnessKind::ClaudeCode, cfg.claude_config_dir.clone()),
                (HarnessKind::Codex, cfg.codex_home.clone()),
                (HarnessKind::Cursor, cfg.cursor_user_dir.clone()),
                (HarnessKind::Cline, cfg.cursor_user_dir.clone()),
                (HarnessKind::Copilot, cfg.vscode_user_dir.clone()),
                (HarnessKind::Cline, cfg.vscode_user_dir.clone()),
                (HarnessKind::Cline, cfg.cline_sessions_dir.clone()),
                (HarnessKind::Cline, cfg.kilo_data_dir.clone()),
                (HarnessKind::OpenCode, cfg.opencode_data_dir.clone()),
                (HarnessKind::Amp, cfg.amp_data_dir.clone()),
                (HarnessKind::Goose, cfg.goose_data_dir.clone()),
            ]
        };
        let usual = folders(&in_a_service);
        let moved = folders(&here).into_iter().zip(usual);
        let moved = moved.filter(|(here, usual)| here != usual);
        let extra = here.extra_harness_dirs.iter();
        moved
            .filter_map(|((kind, dir), _)| Some((kind, dir?)))
            .chain(extra.flat_map(|(kind, dirs)| dirs.iter().map(|dir| (*kind, dir.clone()))))
            .collect()
    }

    fn from_variables(variable: impl Fn(&str) -> Option<OsString>) -> Self {
        let set = |name: &str| variable(name).filter(|value| !value.is_empty());
        // why: the same folder must get the same source ids from a variable and from the config
        let folder = |name: &str| {
            let dir = PathBuf::from(set(name)?);
            Some(std::path::absolute(&dir).unwrap_or(dir))
        };
        let home = set("HOME")
            .or_else(|| set("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let claude_config_dir = folder("CLAUDE_CONFIG_DIR");
        let codex_home = folder("CODEX_HOME");
        let xdg_data = folder("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
        let xdg_config = folder("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let appdata = folder("APPDATA");

        let cursor_user_dir = if cfg!(target_os = "macos") {
            Some(home.join("Library/Application Support/Cursor/User"))
        } else if cfg!(target_os = "windows") {
            appdata.as_ref().map(|a| a.join("Cursor/User"))
        } else {
            Some(xdg_config.join("Cursor/User"))
        };

        let vscode_user_dir = if cfg!(target_os = "macos") {
            Some(home.join("Library/Application Support/Code/User"))
        } else if cfg!(target_os = "windows") {
            appdata.as_ref().map(|a| a.join("Code/User"))
        } else {
            Some(xdg_config.join("Code/User"))
        };

        let goose_data_dir = if cfg!(target_os = "windows") {
            appdata.as_ref().map(|a| a.join("Block/goose/data"))
        } else {
            Some(xdg_data.join("goose"))
        };

        let mut extra_harness_dirs = BTreeMap::new();
        if let Some(dir) = folder("COPILOT_HOME") {
            extra_harness_dirs.insert(HarnessKind::Copilot, vec![dir]);
        }
        if let Some(dir) = folder("GEMINI_CLI_HOME") {
            extra_harness_dirs.insert(HarnessKind::GeminiCli, vec![dir.join(".gemini")]);
        }
        if let Some(dir) = folder("GROK_HOME") {
            extra_harness_dirs.insert(HarnessKind::Grok, vec![dir]);
        }
        let pi_agent_dir = Some(home.join(".pi/agent"));
        let workspace_roots = Vec::new();

        Self {
            claude_config_dir,
            codex_home,
            cursor_user_dir,
            vscode_user_dir,
            cline_sessions_dir: Some(cline::sessions_dir(&home, folder)),
            opencode_data_dir: Some(xdg_data.join("opencode")),
            kilo_data_dir: Some(xdg_data.join("kilo")),
            gemini_dir: Some(home.join(".gemini")),
            pi_agent_dir,
            amp_data_dir: Some(xdg_data.join("amp")),
            goose_data_dir,
            windsurf_dir: Some(home.join(".codeium/windsurf/cascade")),
            workspace_roots,
            extra_harness_dirs,
            home_dir: home,
        }
    }
}

pub trait HarnessAdapter: Send + Sync {
    fn kind(&self) -> HarnessKind;
    fn tier(&self) -> AdapterTier;
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource>;
    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError>;
}

pub fn default_v01_adapters() -> Vec<Box<dyn HarnessAdapter>> {
    vec![
        Box::new(ClaudeCodeAdapter),
        Box::new(CodexAdapter),
        Box::new(CursorAdapter),
        Box::new(CopilotAdapter),
        Box::new(OpenCodeAdapter),
        Box::new(GeminiCliAdapter),
        Box::new(ClineAdapter),
        Box::new(PiAdapter),
        Box::new(AmpAdapter),
        Box::new(GooseAdapter),
        Box::new(GrokAdapter),
        Box::new(AntigravityAdapter),
        Box::new(WindsurfHonestProbe),
    ]
}

pub fn discover_all(cfg: &DiscoveryConfig) -> DiscoveryReport {
    let mut adapters = default_v01_adapters();
    if !cfg.workspace_roots.is_empty() || !cfg.extra_dirs_for(HarnessKind::Aider).is_empty() {
        adapters.push(Box::new(AiderAdapter));
    }
    let (mut sources, mut closed) = (Vec::new(), Vec::new());
    for adapter in adapters {
        let (found, not_let_in) = closed::note_closed(|| adapter.discover(cfg));
        sources.extend(found);
        if adapter.tier() != AdapterTier::Tier3UnsupportedPassive {
            let harness = adapter.kind();
            closed.extend(
                not_let_in
                    .into_iter()
                    .map(|path| ClosedPlace { harness, path }),
            );
        }
    }
    DiscoveryReport { sources, closed }
}

pub fn has_session_log(cfg: &DiscoveryConfig, harness: HarnessKind, session_id: &str) -> bool {
    let sources = adapter_for(harness).map(|a| a.discover(cfg));
    let mut sources = sources.into_iter().flatten();
    sources.any(|s| s.is_log_of(session_id))
}

impl DiscoveredSource {
    pub fn is_log_of(&self, session_id: &str) -> bool {
        // why: Gemini CLI puts only the start of the id into its file name
        let id = match self.harness {
            HarnessKind::GeminiCli => session_id.get(..8).unwrap_or(session_id),
            _ => session_id,
        };
        !id.is_empty() && self.path.to_string_lossy().contains(id)
    }
}

pub fn adapter_for(kind: HarnessKind) -> Option<Box<dyn HarnessAdapter>> {
    default_v01_adapters()
        .into_iter()
        .find(|a| a.kind() == kind)
        .or_else(|| {
            if kind == HarnessKind::Aider {
                Some(Box::new(AiderAdapter))
            } else {
                None
            }
        })
}

pub fn harness_display_name(kind: HarnessKind) -> &'static str {
    match kind {
        HarnessKind::ClaudeCode => "Claude Code",
        HarnessKind::Codex => "Codex CLI",
        HarnessKind::Cursor => "Cursor",
        HarnessKind::Copilot => "GitHub Copilot (VS Code)",
        HarnessKind::OpenCode => "OpenCode",
        HarnessKind::GeminiCli => "Gemini CLI",
        HarnessKind::Antigravity => "Antigravity",
        HarnessKind::Cline => "Cline / Roo / Kilo",
        HarnessKind::Pi => "Pi",
        HarnessKind::Amp => "Amp",
        HarnessKind::Goose => "Goose",
        HarnessKind::Grok => "Grok Build (terminal)",
        HarnessKind::Aider => "Aider",
        HarnessKind::Windsurf => "Windsurf",
        HarnessKind::Otlp => "OTLP",
        HarnessKind::GenericJsonl => "Generic JSONL",
    }
}

pub fn harness_standard_hint(kind: HarnessKind) -> &'static str {
    match kind {
        HarnessKind::ClaudeCode => "~/.claude/projects/*/*.jsonl",
        HarnessKind::Codex => "~/.codex/sessions/**/rollout-*.jsonl",
        HarnessKind::Cursor => {
            "~/.config/Cursor/User/globalStorage/state.vscdb (macOS: ~/Library/Application Support/Cursor/User)"
        }
        HarnessKind::Copilot => {
            "~/.copilot/session-state/*/events.jsonl, <Code>/User/workspaceStorage/*/chatSessions/*.{jsonl,json}"
        }
        HarnessKind::OpenCode => "~/.local/share/opencode/opencode.db",
        HarnessKind::GeminiCli => {
            "~/.gemini/tmp/*/chats/session-*.{jsonl,json} (+ ~/.cache/.gemini from the macOS sandbox)"
        }
        HarnessKind::Antigravity => {
            "~/.gemini/antigravity{-cli,}/brain/*/.system_generated/logs/transcript_full.jsonl"
        }
        HarnessKind::Cline => {
            "~/.cline/data/sessions/* + <Code|Cursor>/User/globalStorage/{claude-dev,roo-cline,kilo-code}/tasks/* (+ ~/.local/share/kilo/kilo.db)"
        }
        HarnessKind::Pi => "~/.pi/agent/sessions/**/*.jsonl",
        HarnessKind::Amp => "~/.local/share/amp/threads/T-*.json",
        HarnessKind::Goose => "~/.local/share/goose/sessions/sessions.db (+ *.jsonl)",
        HarnessKind::Grok => {
            "~/.grok/sessions/*/*/updates.jsonl or ~/.grok/agent-host/sessions/*/session.sqlite"
        }
        HarnessKind::Aider => "<workspace>/.aider.chat.history.md (opt-in workspace roots only)",
        HarnessKind::Windsurf => "~/.codeium/windsurf/cascade/*.pb (unsupported)",
        HarnessKind::Otlp => "http://127.0.0.1:4318/v1/logs",
        HarnessKind::GenericJsonl => "stdin via `tapekeep ingest --format jsonl`",
    }
}

pub fn inspect_harness_inventory(cfg: &DiscoveryConfig) -> Vec<HarnessInventoryItem> {
    let mut out = Vec::new();
    for adapter in default_v01_adapters() {
        let kind = adapter.kind();
        let discovered = adapter.discover(cfg);
        let mut raw_entries: Vec<(String, PathBuf)> = Vec::new();
        match kind {
            HarnessKind::ClaudeCode => {
                raw_entries.push(("default".into(), cfg.home_dir.join(".claude")));
                if let Some(env_dir) = &cfg.claude_config_dir {
                    raw_entries.push(("env".into(), env_dir.clone()));
                }
            }
            HarnessKind::Codex => {
                raw_entries.push(("default".into(), cfg.home_dir.join(".codex")));
                if let Some(env_dir) = &cfg.codex_home {
                    raw_entries.push(("env".into(), env_dir.clone()));
                }
            }
            HarnessKind::Cursor => {
                if let Some(u) = &cfg.cursor_user_dir {
                    raw_entries.push(("default".into(), u.join("globalStorage/state.vscdb")));
                }
            }
            HarnessKind::Copilot => {
                let agent_logs = cfg.home_dir.join(".copilot/session-state");
                raw_entries.push(("default".into(), agent_logs));
                if let Some(vs) = &cfg.vscode_user_dir {
                    raw_entries.push(("default".into(), vs.join("workspaceStorage")));
                    let empty_win = vs.join("globalStorage/emptyWindowChatSessions");
                    if empty_win.exists() {
                        raw_entries.push(("default".into(), empty_win));
                    }
                }
            }
            HarnessKind::OpenCode => {
                if let Some(d) = &cfg.opencode_data_dir {
                    raw_entries.push(("default".into(), d.join("opencode.db")));
                }
            }
            HarnessKind::GeminiCli => {
                if let Some(g) = &cfg.gemini_dir {
                    raw_entries.push(("default".into(), g.join("tmp")));
                }
            }
            HarnessKind::Antigravity => {
                if let Some(g) = &cfg.gemini_dir {
                    let found = antigravity::brain_folders(g).into_iter();
                    raw_entries.extend(found.map(|p| ("default".into(), p)));
                }
            }
            HarnessKind::Cline => {
                if let Some(sessions) = &cfg.cline_sessions_dir {
                    raw_entries.push(("default".into(), sessions.clone()));
                }
                for ext_id in CLINE_FAMILY_EXT_IDS {
                    if let Some(vs) = &cfg.vscode_user_dir {
                        let p = vs.join("globalStorage").join(ext_id).join("tasks");
                        if *ext_id == CLINE_FAMILY_EXT_IDS[0] || p.exists() {
                            raw_entries.push(("default".into(), p));
                        }
                    }
                    if let Some(cur) = &cfg.cursor_user_dir {
                        let p = cur.join("globalStorage").join(ext_id).join("tasks");
                        if p.exists() {
                            raw_entries.push(("default".into(), p));
                        }
                    }
                }
                if let Some(kd) = &cfg.kilo_data_dir {
                    let db = kd.join("kilo.db");
                    if db.exists() {
                        raw_entries.push(("default".into(), db));
                    }
                }
            }
            HarnessKind::Pi => {
                if let Some(p) = &cfg.pi_agent_dir {
                    raw_entries.push(("default".into(), p.clone()));
                }
            }
            HarnessKind::Amp => {
                if let Some(a) = &cfg.amp_data_dir {
                    raw_entries.push(("default".into(), a.join("threads")));
                }
            }
            HarnessKind::Goose => {
                if let Some(g) = &cfg.goose_data_dir {
                    raw_entries.push(("default".into(), g.join("sessions")));
                }
            }
            HarnessKind::Grok => {
                raw_entries.push(("default".into(), cfg.home_dir.join(".grok")));
            }
            HarnessKind::Aider => {
                for r in &cfg.workspace_roots {
                    raw_entries.push(("custom".into(), r.clone()));
                }
            }
            HarnessKind::Windsurf => {
                if let Some(w) = &cfg.windsurf_dir {
                    raw_entries.push(("default".into(), w.clone()));
                }
            }
            HarnessKind::Otlp | HarnessKind::GenericJsonl => {}
        }
        for custom in cfg.extra_dirs_for(kind) {
            raw_entries.push(("custom".into(), custom.clone()));
        }

        let mut seen = HashSet::new();
        let mut locations: Vec<HarnessLocationEntry> = Vec::new();
        for (origin, path) in raw_entries {
            let key = canonical_or_clone(&path);
            if !seen.insert(key) {
                continue;
            }
            let exists = path.exists();
            let is_closed = path.try_exists().is_err_and(|e| safe_fs::is_denied(&e))
                || path.read_dir().is_err_and(|e| safe_fs::is_denied(&e));
            locations.push(HarnessLocationEntry {
                origin,
                path,
                exists,
                is_closed,
                source_count: 0,
                total_bytes: 0,
            });
        }

        let canon_locs: Vec<PathBuf> = locations
            .iter()
            .map(|l| canonical_or_clone(&l.path))
            .collect();
        for src in &discovered {
            let src_canon = canonical_or_clone(&src.path);
            let best_idx = canon_locs
                .iter()
                .enumerate()
                .filter(|(_, root)| src_canon == **root || src_canon.starts_with(root))
                .max_by_key(|(_, root)| root.as_os_str().len())
                .map(|(idx, _)| idx);
            if let Some(idx) = best_idx {
                locations[idx].source_count += 1;
                locations[idx].total_bytes =
                    locations[idx].total_bytes.saturating_add(src.size_bytes);
            }
        }

        let total_sources = discovered.len();
        let total_bytes: u64 = discovered.iter().map(|s| s.size_bytes).sum();
        out.push(HarnessInventoryItem {
            harness: kind,
            display_name: harness_display_name(kind).to_string(),
            tier: adapter.tier(),
            standard_location_hint: harness_standard_hint(kind).to_string(),
            locations,
            total_sources,
            total_bytes,
        });
    }
    out
}

const CLINE_FAMILY_EXT_IDS: &[&str] = &[
    "saoudrizwan.claude-dev",
    "rooveterinaryinc.roo-cline",
    "kilocode.kilo-code",
];

#[derive(Debug)]
pub struct ClaudeCodeAdapter;
#[derive(Debug)]
pub struct CodexAdapter;
#[derive(Debug)]
pub struct CursorAdapter;
#[derive(Debug)]
pub struct CopilotAdapter;
#[derive(Debug)]
pub struct OpenCodeAdapter;
#[derive(Debug)]
pub struct GeminiCliAdapter;
#[derive(Debug)]
pub struct AntigravityAdapter;
#[derive(Debug)]
pub struct ClineAdapter;
#[derive(Debug)]
pub struct PiAdapter;
#[derive(Debug)]
pub struct AmpAdapter;
#[derive(Debug)]
pub struct GooseAdapter;
#[derive(Debug)]
pub struct GrokAdapter;
#[derive(Debug)]
pub struct AiderAdapter;
#[derive(Debug)]
pub struct WindsurfHonestProbe;

impl HarnessAdapter for ClaudeCodeAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::ClaudeCode
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let default_dir = cfg.home_dir.join(".claude");
        let mut out = Vec::new();
        let mut seen_files = HashSet::new();
        for root in dedup_paths(cfg.claude_folders()) {
            let base = resolve_subpath_or_self(&root, "projects");
            let profile = profile_label_for(&root, &default_dir, &["projects"]);
            // why: sub-agents of a workflow lie in <project>/<session>/subagents/workflows/<run>
            collect_files_with_ext(&base, "jsonl", 6, &mut |path, size| {
                if path.strip_prefix(&base).is_ok_and(is_agent_journal) {
                    return;
                }
                if !seen_files.insert(canonical_or_clone(&path)) {
                    return;
                }
                let id = format!(
                    "claude-code:{}",
                    blake3_hex(path.to_string_lossy().as_bytes())
                );
                let note = match &profile {
                    Some(p) => format!(
                        "append-only JSONL [profile: {p}] (captures before 30-day cleanupPeriodDays sweep)"
                    ),
                    None => {
                        "append-only JSONL (captures before 30-day cleanupPeriodDays sweep)".into()
                    }
                };
                out.push(DiscoveredSource {
                    source_id: id,
                    harness: HarnessKind::ClaudeCode,
                    tier: AdapterTier::Tier1Verified,
                    path,
                    size_bytes: size,
                    note,
                    repo_slug: None,
                });
            });
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        let fallback_ses = source
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("claude-session")
            .to_string();
        let parent_ses = source
            .path
            .ancestors()
            .find(|p| p.file_name().is_some_and(|n| n == "subagents"))
            .and_then(|p| p.parent()?.file_name()?.to_str())
            .map(str::to_string);
        let start = parent_ses
            .as_ref()
            .and_then(|_| ClaudeAgentStart::read(&source.path))
            .unwrap_or_default();

        tail_jsonl_file(
            &source.path,
            &source.source_id,
            "claude-code",
            prev,
            |(): &mut (), line, repos| {
                let repo_slug = serde_json::from_str::<serde_json::Value>(line.text)
                    .ok()
                    .and_then(|v| repos.slug(v.get("cwd")?.as_str()?));
                let mut frag = parse_claude_code_line(
                    namespace,
                    &fallback_ses,
                    parent_ses.as_deref(),
                    line.num,
                    line.text,
                    line.fallback_time,
                    repo_slug,
                )?;
                for ses in frag.sessions.values_mut() {
                    start.add_to(ses, namespace);
                }
                Some(frag)
            },
        )
    }
}

// why: the lines of every sub-agent name the main chat, and only this small file says which agent started it
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ClaudeAgentStart {
    tool_use_id: Option<String>,
    parent_agent_id: Option<String>,
}

impl ClaudeAgentStart {
    fn read(log: &Path) -> Option<Self> {
        let path = log.with_extension("meta.json");
        let (file, _) = safe_fs::open_regular_path(&path, 1 << 20).ok()?;
        serde_json::from_reader(std::io::BufReader::new(file)).ok()
    }

    fn add_to(&self, ses: &mut SessionUpsert, namespace: &str) {
        let filled = |id: &&String| !id.is_empty();
        if let Some(agent) = self.parent_agent_id.as_ref().filter(filled) {
            let log = format!("agent-{}", agent.trim_start_matches("agent-"));
            ses.parent_session_uid = Some(tapekeep_schema::derive_session_uid(
                namespace,
                HarnessKind::ClaudeCode,
                &log,
            ));
        }
        ses.parent_call_id = self.tool_use_id.clone().filter(|id| !id.is_empty());
    }
}

fn is_agent_journal(in_projects: &Path) -> bool {
    let name = in_projects.file_name().and_then(|n| n.to_str());
    in_projects.iter().any(|part| part == "subagents")
        && !name.is_some_and(|n| n.starts_with("agent-"))
}

impl HarnessAdapter for CodexAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Codex
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let default_dir = cfg.home_dir.join(".codex");
        let mut roots = Vec::new();
        if let Some(custom) = &cfg.codex_home {
            roots.push(custom.clone());
        }
        roots.push(default_dir.clone());
        roots.extend(cfg.extra_dirs_for(HarnessKind::Codex).iter().cloned());

        let mut out = Vec::new();
        let mut seen_files = HashSet::new();
        for root in dedup_paths(roots) {
            let base = resolve_subpath_or_self(&root, "sessions");
            let profile = profile_label_for(&root, &default_dir, &["sessions"]);
            collect_files_with_ext(&base, "jsonl", 5, &mut |path, size| {
                if !seen_files.insert(canonical_or_clone(&path)) {
                    return;
                }
                let id = format!("codex:{}", blake3_hex(path.to_string_lossy().as_bytes()));
                let note = match &profile {
                    Some(p) => format!(
                        "append-only rollout JSONL [profile: {p}] (monotonic total_token_usage diff)"
                    ),
                    None => "append-only rollout JSONL (monotonic total_token_usage diff)".into(),
                };
                out.push(DiscoveredSource {
                    source_id: id,
                    harness: HarnessKind::Codex,
                    tier: AdapterTier::Tier1Verified,
                    path,
                    size_bytes: size,
                    note,
                    repo_slug: None,
                });
            });
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        let fallback_ses = source
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("codex-session")
            .to_string();
        tail_jsonl_file(
            &source.path,
            &source.source_id,
            "codex",
            prev.filter(|prev| !was_passed_over(&source.path, prev)),
            |state: &mut CodexRolloutState, line, repos| {
                if state.is_new() {
                    state.old_form = OldLog::opened_by(line.text, &source.path);
                }
                parse_codex_line(
                    namespace,
                    &fallback_ses,
                    line.num,
                    line.text,
                    line.fallback_time,
                    state,
                    |folder| repos.slug(folder),
                )
            },
        )
    }
}

impl HarnessAdapter for CursorAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Cursor
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let mut roots = Vec::new();
        if let Some(user_dir) = &cfg.cursor_user_dir {
            roots.push(user_dir.clone());
        }
        roots.extend(cfg.extra_dirs_for(HarnessKind::Cursor).iter().cloned());

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for root in dedup_paths(roots) {
            let db = if closed::is_file(&root) {
                root
            } else if closed::is_file(&root.join("globalStorage/state.vscdb")) {
                root.join("globalStorage/state.vscdb")
            } else {
                root.join("state.vscdb")
            };
            if let Ok(meta) = closed::look_at(&db)
                && !meta.file_type().is_symlink()
                && meta.file_type().is_file()
                && seen.insert(canonical_or_clone(&db))
            {
                out.push(DiscoveredSource {
                    source_id: format!("cursor:{}", blake3_hex(db.to_string_lossy().as_bytes())),
                    harness: HarnessKind::Cursor,
                    tier: AdapterTier::Tier1Verified,
                    path: db,
                    size_bytes: meta.len(),
                    note: "SQLite WAL state.vscdb (non-blocking micro-batch READONLY <15ms tx)"
                        .into(),
                    repo_slug: None,
                });
            }
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        cursor::poll_cursor_db(namespace, source, prev)
    }
}

impl HarnessAdapter for OpenCodeAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::OpenCode
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let mut roots = Vec::new();
        if let Some(data_dir) = &cfg.opencode_data_dir {
            roots.push(data_dir.clone());
        }
        roots.extend(cfg.extra_dirs_for(HarnessKind::OpenCode).iter().cloned());

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for root in dedup_paths(roots) {
            let db = if closed::is_file(&root) {
                root
            } else {
                root.join("opencode.db")
            };
            if let Ok(meta) = closed::look_at(&db)
                && !meta.file_type().is_symlink()
                && meta.file_type().is_file()
                && seen.insert(canonical_or_clone(&db))
            {
                out.push(DiscoveredSource {
                    source_id: format!("opencode:{}", blake3_hex(db.to_string_lossy().as_bytes())),
                    harness: HarnessKind::OpenCode,
                    tier: AdapterTier::Tier1Verified,
                    path: db,
                    size_bytes: meta.len(),
                    note: "SQLite opencode.db (non-blocking micro-batch READONLY)".into(),
                    repo_slug: None,
                });
            }
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        opencode::poll_opencode_db(namespace, source, prev, HarnessKind::OpenCode)
    }
}

// why: in the sandbox of macOS, Gemini CLI saves its chats in .cache/.gemini, not in .gemini
fn gemini_folders(root: &Path) -> [PathBuf; 3] {
    let home = match root.parent() {
        Some(home) if root.ends_with(".gemini") => home,
        _ => root,
    };
    [
        root.into(),
        home.join(".gemini"),
        home.join(".cache/.gemini"),
    ]
}

impl HarnessAdapter for GeminiCliAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::GeminiCli
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let mut roots = Vec::new();
        if let Some(gemini) = &cfg.gemini_dir {
            roots.push(gemini.clone());
        }
        roots.extend(cfg.extra_dirs_for(HarnessKind::GeminiCli).iter().cloned());

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for root in dedup_paths(roots.iter().flat_map(|r| gemini_folders(r)).collect()) {
            let base = resolve_subpath_or_self(&root, "tmp");
            for ext in ["json", "jsonl"] {
                collect_files_with_ext(&base, ext, 5, &mut |path, size| {
                    if gemini::is_session_file(&path) && seen.insert(canonical_or_clone(&path)) {
                        out.push(DiscoveredSource {
                            source_id: format!(
                                "gemini-cli:{}",
                                blake3_hex(path.to_string_lossy().as_bytes())
                            ),
                            harness: HarnessKind::GeminiCli,
                            tier: AdapterTier::Tier1Verified,
                            path,
                            size_bytes: size,
                            note: "session file (new events only)".into(),
                            repo_slug: None,
                        });
                    }
                });
            }
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        gemini::poll_gemini_file(namespace, source, prev)
    }
}

impl HarnessAdapter for ClineAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Cline
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut task_roots = Vec::new();
        let mut kilo_dbs = Vec::new();
        let mut session_roots: Vec<PathBuf> = cfg.cline_sessions_dir.iter().cloned().collect();

        for editor_root in [&cfg.vscode_user_dir, &cfg.cursor_user_dir]
            .into_iter()
            .flatten()
        {
            for ext_id in CLINE_FAMILY_EXT_IDS {
                task_roots.push(editor_root.join("globalStorage").join(ext_id).join("tasks"));
            }
        }
        if let Some(kd) = &cfg.kilo_data_dir {
            kilo_dbs.push(kd.join("kilo.db"));
        }
        for custom in cfg.extra_dirs_for(HarnessKind::Cline) {
            if closed::is_file(custom) && custom.extension().and_then(|s| s.to_str()) == Some("db")
            {
                kilo_dbs.push(custom.clone());
                continue;
            }
            if closed::is_file(&custom.join("kilo.db")) {
                kilo_dbs.push(custom.join("kilo.db"));
            }
            if let Some(sessions) = cline::sessions_dir_inside(custom) {
                session_roots.push(sessions);
                continue;
            }
            let mut matched_ext = false;
            for ext_id in CLINE_FAMILY_EXT_IDS {
                let candidate = custom.join("globalStorage").join(ext_id).join("tasks");
                if closed::is_dir(&candidate) {
                    task_roots.push(candidate);
                    matched_ext = true;
                }
            }
            if !matched_ext {
                // why: CLINE_SESSION_DATA_DIR can give the folder with the sessions any name
                cline::discover_sessions(custom, &mut seen, &mut out);
                task_roots.push(resolve_subpath_or_self(custom, "tasks"));
            }
        }

        for root in dedup_paths(session_roots) {
            task_roots.push(root.with_file_name("tasks"));
            cline::discover_sessions(&root, &mut seen, &mut out);
        }

        for base in dedup_paths(task_roots) {
            collect_files_with_ext(&base, "json", 3, &mut |path, size| {
                let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if fname == "api_conversation_history.json"
                    && seen.insert(canonical_or_clone(&path))
                {
                    let id = format!("cline:{}", blake3_hex(path.to_string_lossy().as_bytes()));
                    out.push(DiscoveredSource {
                        source_id: id,
                        harness: HarnessKind::Cline,
                        tier: AdapterTier::Tier1Verified,
                        path,
                        size_bytes: size,
                        note:
                            "Cline / Roo / Kilo task api_conversation_history.json (snapshot-diff)"
                                .into(),
                        repo_slug: None,
                    });
                }
            });
        }

        for db in dedup_paths(kilo_dbs) {
            if let Ok(meta) = closed::look_at(&db)
                && !meta.file_type().is_symlink()
                && meta.file_type().is_file()
                && seen.insert(canonical_or_clone(&db))
            {
                out.push(DiscoveredSource {
                    source_id: format!(
                        "cline-kilo:{}",
                        blake3_hex(db.to_string_lossy().as_bytes())
                    ),
                    harness: HarnessKind::Cline,
                    tier: AdapterTier::Tier1Verified,
                    path: db,
                    size_bytes: meta.len(),
                    note: "Kilo Code CLI SQLite kilo.db (non-blocking micro-batch READONLY)".into(),
                    repo_slug: None,
                });
            }
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        if source.path.extension().and_then(|s| s.to_str()) == Some("db") {
            return opencode::poll_opencode_db(namespace, source, prev, HarnessKind::Cline);
        }
        if cline::is_messages_file(&source.path) {
            return cline::poll_session(namespace, source, prev);
        }
        cline_tasks::poll_task(namespace, source, prev)
    }
}

impl HarnessAdapter for AmpAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Amp
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut roots = Vec::new();
        if let Some(amp) = &cfg.amp_data_dir {
            roots.push(amp.clone());
        }
        roots.extend(cfg.extra_dirs_for(HarnessKind::Amp).iter().cloned());

        for root in dedup_paths(roots) {
            let base = resolve_subpath_or_self(&root, "threads");
            collect_files_with_ext(&base, "json", 2, &mut |path, size| {
                if seen.insert(canonical_or_clone(&path)) {
                    out.push(DiscoveredSource {
                        source_id: format!("amp:{}", blake3_hex(path.to_string_lossy().as_bytes())),
                        harness: HarnessKind::Amp,
                        tier: AdapterTier::Tier1Verified,
                        path,
                        size_bytes: size,
                        note: "Amp thread JSON (snapshot-diff)".into(),
                        repo_slug: None,
                    });
                }
            });
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        amp::poll_thread(namespace, source, prev)
    }
}

impl HarnessAdapter for GooseAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Goose
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut roots = Vec::new();
        if let Some(goose) = &cfg.goose_data_dir {
            roots.push(goose.clone());
        }
        roots.extend(cfg.extra_dirs_for(HarnessKind::Goose).iter().cloned());

        for root in dedup_paths(roots) {
            if closed::is_file(&root) {
                if let Ok(meta) = closed::look_at(&root)
                    && !meta.file_type().is_symlink()
                    && seen.insert(canonical_or_clone(&root))
                {
                    let is_db = root.extension().and_then(|s| s.to_str()) == Some("db");
                    out.push(DiscoveredSource {
                        source_id: format!(
                            "goose:{}",
                            blake3_hex(root.to_string_lossy().as_bytes())
                        ),
                        harness: HarnessKind::Goose,
                        tier: AdapterTier::Tier1Verified,
                        path: root,
                        size_bytes: meta.len(),
                        note: if is_db {
                            "Goose SQLite sessions.db (non-blocking micro-batch READONLY)".into()
                        } else {
                            "Goose session JSONL (append-only tail)".into()
                        },
                        repo_slug: None,
                    });
                }
                continue;
            }
            let base = resolve_subpath_or_self(&root, "sessions");
            let db = base.join("sessions.db");
            if let Ok(meta) = closed::look_at(&db)
                && !meta.file_type().is_symlink()
                && meta.file_type().is_file()
                && seen.insert(canonical_or_clone(&db))
            {
                out.push(DiscoveredSource {
                    source_id: format!("goose:{}", blake3_hex(db.to_string_lossy().as_bytes())),
                    harness: HarnessKind::Goose,
                    tier: AdapterTier::Tier1Verified,
                    path: db,
                    size_bytes: meta.len(),
                    note: "Goose SQLite sessions.db (non-blocking micro-batch READONLY)".into(),
                    repo_slug: None,
                });
            }
            collect_files_with_ext(&base, "jsonl", 2, &mut |path, size| {
                if seen.insert(canonical_or_clone(&path)) {
                    out.push(DiscoveredSource {
                        source_id: format!(
                            "goose:{}",
                            blake3_hex(path.to_string_lossy().as_bytes())
                        ),
                        harness: HarnessKind::Goose,
                        tier: AdapterTier::Tier1Verified,
                        path,
                        size_bytes: size,
                        note: "Goose legacy session JSONL (append-only tail)".into(),
                        repo_slug: None,
                    });
                }
            });
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        if source.path.extension().and_then(|s| s.to_str()) == Some("db") {
            return goose::poll_goose_db(namespace, source, prev);
        }
        goose::poll_goose_jsonl(namespace, source, prev)
    }
}

impl HarnessAdapter for GrokAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Grok
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let mut roots = vec![cfg.home_dir.join(".grok")];
        roots.extend(cfg.extra_dirs_for(HarnessKind::Grok).iter().cloned());
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for root in dedup_paths(roots) {
            let grok2_dir = resolve_subpath_or_self(&root, "agent-host");
            let grok2_dir = resolve_subpath_or_self(&grok2_dir, "sessions");
            let grok1_dir = resolve_subpath_or_self(&root, "sessions");
            let mut add = |path: PathBuf, size, name, note: &str| {
                if path.file_name().is_some_and(|n| n == name)
                    && seen.insert(canonical_or_clone(&path))
                {
                    out.push(DiscoveredSource {
                        source_id: format!(
                            "grok:{}",
                            blake3_hex(path.to_string_lossy().as_bytes())
                        ),
                        harness: HarnessKind::Grok,
                        tier: AdapterTier::Tier1Verified,
                        path,
                        size_bytes: size,
                        note: note.into(),
                        repo_slug: None,
                    });
                }
            };
            collect_files_with_ext(&grok2_dir, "sqlite", 2, &mut |path, size| {
                let note = "Grok Build 2 SQLite session.sqlite, one per chat (READONLY)";
                add(path, size, grok::CHAT_DATABASE, note);
            });
            collect_files_with_ext(&grok1_dir, "jsonl", 3, &mut |path, size| {
                let note = "Grok Build 1 updates.jsonl, one per chat";
                add(path, size, grok_log::CHAT_LOG, note);
            });
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        if source
            .path
            .file_name()
            .is_some_and(|n| n == grok_log::CHAT_LOG)
        {
            return grok_log::poll_grok_log(namespace, source, prev);
        }
        grok::poll_grok_chat(namespace, source, prev)
    }
}

impl HarnessAdapter for PiAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Pi
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let default_dir = cfg.home_dir.join(".pi/agent");
        let mut roots = Vec::new();
        if let Some(pi_dir) = &cfg.pi_agent_dir {
            roots.push(pi_dir.clone());
        }
        roots.extend(cfg.extra_dirs_for(HarnessKind::Pi).iter().cloned());

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for root in dedup_paths(roots) {
            let base = if closed::is_dir(&root.join("agent/sessions")) {
                root.join("agent/sessions")
            } else {
                resolve_subpath_or_self(&root, "sessions")
            };
            let profile = profile_label_for(&root, &default_dir, &["agent", "sessions"]);
            collect_files_with_ext(&base, "jsonl", 3, &mut |path, size| {
                if !seen.insert(canonical_or_clone(&path)) {
                    return;
                }
                let id = format!("pi:{}", blake3_hex(path.to_string_lossy().as_bytes()));
                let note = match &profile {
                    Some(p) => format!(
                        "directed-tree JSONL [profile: {p}] preserving /fork and /tree lineage"
                    ),
                    None => "directed-tree JSONL preserving /fork and /tree lineage".into(),
                };
                out.push(DiscoveredSource {
                    source_id: id,
                    harness: HarnessKind::Pi,
                    tier: AdapterTier::Tier1Verified,
                    path,
                    size_bytes: size,
                    note,
                    repo_slug: None,
                });
            });
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        let fallback_ses = source
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("pi-session")
            .to_string();
        tail_jsonl_file(
            &source.path,
            &source.source_id,
            "pi",
            prev,
            |session_id: &mut Option<String>, line, repos| {
                let header = serde_json::from_str::<serde_json::Value>(line.text)
                    .ok()
                    .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("session"));
                let from_header = |key| header.as_ref()?.get(key)?.as_str();
                // why: only the header names the session; a custom id need not match the file name
                let session_id = session_id
                    .get_or_insert_with(|| from_header("id").unwrap_or(&fallback_ses).to_string());
                let repo_slug = source
                    .repo_slug
                    .clone()
                    .or_else(|| repos.slug(from_header("cwd")?));
                parse_pi_line(
                    namespace,
                    session_id,
                    line.num,
                    line.text,
                    line.fallback_time,
                    repo_slug,
                )
            },
        )
    }
}

impl HarnessAdapter for AiderAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Aider
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier1Verified
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut roots = cfg.workspace_roots.clone();
        roots.extend(cfg.extra_dirs_for(HarnessKind::Aider).iter().cloned());
        for root in dedup_paths(roots) {
            let history = root.join(".aider.chat.history.md");
            let Ok(meta) = closed::look_at(&history) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            if !seen.insert(canonical_or_clone(&history)) {
                continue;
            }
            let repo_slug = resolve_repo_context(&root).and_then(|r| r.repo_slug);
            let id = format!("aider:{}", blake3_hex(history.to_string_lossy().as_bytes()));
            out.push(DiscoveredSource {
                source_id: id,
                harness: HarnessKind::Aider,
                tier: AdapterTier::Tier1Verified,
                path: history,
                size_bytes: meta.len(),
                note: "explicit workspace-root .aider.chat.history.md (snapshot-diff)".into(),
                repo_slug,
            });
        }
        out
    }

    fn poll_incremental(
        &self,
        namespace: &str,
        source: &DiscoveredSource,
        prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        aider::poll_history(namespace, source, prev)
    }
}

impl HarnessAdapter for WindsurfHonestProbe {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Windsurf
    }
    fn tier(&self) -> AdapterTier {
        AdapterTier::Tier3UnsupportedPassive
    }
    fn discover(&self, cfg: &DiscoveryConfig) -> Vec<DiscoveredSource> {
        let Some(dir) = &cfg.windsurf_dir else {
            return vec![];
        };
        let mut count = 0u64;
        let mut total_bytes = 0u64;
        collect_files_with_ext(dir, "pb", 2, &mut |_, sz| {
            count += 1;
            total_bytes += sz;
        });
        if count == 0 {
            return vec![];
        }
        vec![DiscoveredSource {
            source_id: format!("windsurf:{}", blake3_hex(dir.to_string_lossy().as_bytes())),
            harness: HarnessKind::Windsurf,
            tier: AdapterTier::Tier3UnsupportedPassive,
            path: dir.clone(),
            size_bytes: total_bytes,
            note: format!(
                "detected {count} .pb file(s): unsupported, Tapekeep cannot read this format"
            ),
            repo_slug: None,
        }]
    }

    fn poll_incremental(
        &self,
        _namespace: &str,
        _source: &DiscoveredSource,
        _prev: Option<&SourceCheckpoint>,
    ) -> Result<PollOutput, HarnessError> {
        Ok(PollOutput::default())
    }
}

// why: file times move in steps, so a write just after a look can leave the time unchanged
fn has_just_changed(changed_ns: i64) -> bool {
    let now = chrono::Utc::now().timestamp_nanos_opt();
    now.is_none_or(|now| now.saturating_sub(changed_ns) < 1_000_000_000)
}

fn wal_mtime_ns(db: &Path) -> i64 {
    mtime_ns(Path::new(&format!("{}-wal", db.display())))
}

fn mtime_ns(file: &Path) -> i64 {
    std::fs::symlink_metadata(file)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

fn canonical_or_clone(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in paths {
        if seen.insert(canonical_or_clone(&p)) {
            out.push(p);
        }
    }
    out
}

fn resolve_subpath_or_self(root: &Path, child: &str) -> PathBuf {
    let joined = root.join(child);
    if closed::is_dir(&joined) {
        return joined;
    }
    if root.file_name().and_then(|s| s.to_str()) == Some(child) {
        return root.to_path_buf();
    }
    joined
}

fn profile_label_for(root: &Path, default_dir: &Path, skip_names: &[&str]) -> Option<String> {
    if canonical_or_clone(root) == canonical_or_clone(default_dir) {
        return None;
    }
    let name = root.file_name().and_then(|s| s.to_str())?;
    if skip_names.contains(&name) {
        return root
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(str::to_string);
    }
    Some(name.to_string())
}

fn decode_file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.is_empty() {
        return None;
    }
    // why: Windows writes C:\work as file:///c%3A/work and \\wsl\work as file://wsl/work
    if !decoded.starts_with('/') {
        return Some(PathBuf::from(format!("//{decoded}")));
    }
    let after_slash = decoded.as_bytes().get(1..3);
    let has_drive = after_slash.is_some_and(|d| d[0].is_ascii_alphabetic() && d[1] == b':');
    Some(PathBuf::from(&decoded[usize::from(has_drive)..]))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn vscode_workspace_folder(ws_dir: &Path) -> Option<PathBuf> {
    let (mut f, _) = open_regular_path(&ws_dir.join("workspace.json"), 256 * 1024).ok()?;
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut f, &mut raw).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let uri = val
        .get("folder")
        .or_else(|| val.get("workspace"))
        .and_then(|v| v.as_str())?;
    decode_file_uri_to_path(uri)
}

fn collect_files_with_ext<F>(dir: &Path, ext: &str, max_depth: usize, cb: &mut F)
where
    F: FnMut(PathBuf, u64),
{
    if max_depth == 0 || !closed::is_dir(dir) {
        return;
    }
    for p in closed::list(dir) {
        let Ok(meta) = closed::look_at(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_files_with_ext(&p, ext, max_depth - 1, cb);
        } else if meta.is_file() && p.extension().and_then(|s| s.to_str()) == Some(ext) {
            cb(p, meta.len());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use std::io::Write;
    use tapekeep_schema::EventKind;
    use tempfile::tempdir;

    pub(crate) fn forward(path: &Path) -> String {
        path.to_string_lossy().replace('\\', "/")
    }

    pub(crate) fn file_uri(path: &Path) -> String {
        format!("file:///{}", forward(path).trim_start_matches('/'))
    }

    #[test]
    fn folder_addresses_become_paths_on_every_system() {
        for (uri, path) in [
            ("file:///home/me/my%20work", "/home/me/my work"),
            ("file:///c%3A/Users/me/work", "c:/Users/me/work"),
            ("file:///D:/work", "D:/work"),
            (
                "file://wsl.localhost/Ubuntu/home/me",
                "//wsl.localhost/Ubuntu/home/me",
            ),
            ("file:///c", "/c"),
        ] {
            assert_eq!(decode_file_uri_to_path(uri), Some(PathBuf::from(path)));
        }
    }

    #[test]
    fn what_claude_code_writes_itself_is_not_a_prompt() {
        let parse = |extra: Value, content: Value| {
            let mut line = json!({"type": "user", "uuid": "u", "sessionId": "s", "timestamp": "2026-12-20T10:00:00.000Z",
                "message": {"role": "user", "content": content}});
            let fields = extra.as_object().unwrap().clone();
            line.as_object_mut().unwrap().extend(fields);
            let frag = parse_claude_code_line(
                "t",
                "s",
                None,
                1,
                &line.to_string(),
                chrono::Utc::now(),
                None,
            );
            let event = frag.unwrap().events.remove(0);
            (event.event_kind, event.role.unwrap(), event.text_body)
        };
        for (extra, text) in [
            (
                json!({"origin": {"kind": "task-notification"}, "promptSource": "system"}),
                "<task-notification> done",
            ),
            (json!({"origin": {"kind": "peer"}}), "from another session"),
            (json!({"promptSource": "system"}), "note"),
            (json!({"isMeta": true}), "Caveat"),
            (json!({"isCompactSummary": true}), "Summary so far"),
            (json!({}), "<local-command-stdout>ok</local-command-stdout>"),
            (json!({}), "<bash-stdout>ok</bash-stdout>"),
        ] {
            let note = (EventKind::Meta, "system".to_string(), text.to_string());
            assert_eq!(parse(extra.clone(), json!(text)), note);
            assert_eq!(parse(extra, json!([{"type": "text", "text": text}])), note);
        }
        for extra in [
            json!({}),
            json!({"promptSource": "typed"}),
            json!({"promptSource": "sdk"}),
            json!({"origin": {"kind": "human"}, "promptSource": "queued"}),
        ] {
            let (kind, role, _) = parse(extra, json!("<command-name>/fix</command-name>"));
            assert_eq!((kind, role.as_str()), (EventKind::UserMsg, "user"));
        }
        let result = json!([{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]);
        assert_eq!(
            parse(json!({"isMeta": true}), result).0,
            EventKind::ToolResult
        );
    }

    #[test]
    fn claude_code_sub_agents_are_sessions_of_their_own_and_calls_count_once() {
        let home = tempdir().unwrap();
        let project = home.path().join(".claude/projects/p");
        let write = |file: &str, lines: &[Value]| {
            let path = project.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text: Vec<String> = lines.iter().map(|l| format!("{l}\n")).collect();
            std::fs::write(path, text.concat()).unwrap();
        };
        let line = |uuid: &str, kind: &str, content: &Value| {
            json!({"type": kind, "uuid": uuid, "sessionId": "main", "timestamp": "2026-12-20T10:00:00.000Z",
                "message": {"role": kind, "content": content}})
        };
        let copy = |role: &str, content: &Value| {
            json!({"type": "api-request-blob", "sessionId": "main", "hash": "h",
                "message": {"role": role, "content": content}})
        };
        let call =
            json!([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}]);
        let failed = json!([{"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "no"}]);
        write(
            "main.jsonl",
            &[
                line("u1", "user", &json!("hi")),
                line("a1", "assistant", &call),
                line("u2", "user", &failed),
                copy("assistant", &call),
                copy("user", &failed),
            ],
        );
        for agent in ["agent-a1", "workflows/wf_1/agent-b2"] {
            let file = format!("main/subagents/{agent}.jsonl");
            write(&file, &[line(agent, "user", &json!("look"))]);
        }
        let journal = json!({"type": "started", "key": "k", "agentId": "b2"});
        write("main/subagents/workflows/wf_1/journal.jsonl", &[journal]);

        let mut sessions = BTreeMap::new();
        for src in ClaudeCodeAdapter.discover(&empty_cfg(home.path())) {
            let out = ClaudeCodeAdapter.poll_incremental("t", &src, None).unwrap();
            assert_eq!(out.sessions.len(), 1);
            let ses = out.sessions[0].clone();
            sessions.insert(ses.external_session_id.clone(), (ses, out.events));
        }
        let ids: Vec<_> = sessions.keys().map(String::as_str).collect();
        assert_eq!(ids, ["agent-a1", "agent-b2", "main"]);
        let (main, events) = &sessions["main"];
        assert_eq!(main.parent_session_uid, None);
        for agent in &ids[..2] {
            let parent = sessions[*agent].0.parent_session_uid.as_ref();
            assert_eq!(parent, Some(&main.session_uid));
        }
        let kinds: Vec<_> = events.iter().map(|e| e.event_kind).collect();
        assert_eq!(kinds[1..3], [EventKind::ToolCall, EventKind::ToolResult]);
        assert_eq!(kinds[3..], [EventKind::Meta, EventKind::Meta]);
        assert_eq!(events.iter().filter(|e| e.tool_call.is_some()).count(), 2);
    }

    pub(crate) fn empty_cfg(home: &Path) -> DiscoveryConfig {
        DiscoveryConfig {
            home_dir: home.to_path_buf(),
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
            workspace_roots: vec![],
            extra_harness_dirs: BTreeMap::new(),
        }
    }

    #[test]
    fn only_folders_away_from_their_usual_place_come_from_the_shell() {
        let home = std::path::absolute("home").unwrap();
        let folders = |set: &[(&str, &str)]| {
            DiscoveryConfig::folders_from_variables(|name| match name {
                "HOME" => Some(home.clone().into()),
                _ => {
                    let (_, dir) = set.iter().find(|(known, _)| *known == name)?;
                    Some(match dir.is_empty() {
                        true => OsString::new(),
                        false => home.join(dir).into(),
                    })
                }
            })
        };
        assert_eq!(folders(&[]), []);
        let usual = [("XDG_DATA_HOME", ".local/share"), ("CLINE_DIR", ".cline")];
        assert_eq!(folders(&usual), []);
        assert_eq!(folders(&[("CODEX_HOME", ""), ("GROK_HOME", "")]), []);
        for (variable, sessions) in [
            ("CLINE_DIR", "moved/data/sessions"),
            ("CLINE_DATA_DIR", "moved/sessions"),
            ("CLINE_SESSION_DATA_DIR", "moved"),
        ] {
            let cline = [(HarnessKind::Cline, home.join(sessions))];
            assert_eq!(folders(&[(variable, "moved")]), cline);
        }
    }

    #[test]
    fn claude_code_dedup_key_and_partial_trailing_line_tailing() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("projects/-tmp-app");
        std::fs::create_dir_all(&proj).unwrap();
        let session_file = proj.join("sess-123.jsonl");

        let line1 = r#"{"type":"assistant","uuid":"u1","timestamp":"2026-12-14T10:00:00Z","sessionId":"sess-123","message":{"id":"msg_1","role":"assistant","model":"claude-opus-4-6","content":[{"type":"thinking","thinking":"hmm"}],"usage":{"input_tokens":100,"output_tokens":20,"cache_read_input_tokens":500}}}"#;
        let line2 = r#"{"type":"assistant","uuid":"u2","timestamp":"2026-12-14T10:00:01Z","sessionId":"sess-123","message":{"id":"msg_1","role":"assistant","model":"claude-opus-4-6","content":[{"type":"text","text":"done"}],"usage":{"input_tokens":100,"output_tokens":20,"cache_read_input_tokens":500}}}"#;
        let partial = r#"{"type":"user","uuid":"u3""#;

        std::fs::write(&session_file, format!("{line1}\n{line2}\n{partial}")).unwrap();

        let mut cfg = empty_cfg(dir.path());
        cfg.claude_config_dir = Some(dir.path().to_path_buf());
        let adapter = ClaudeCodeAdapter;
        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 1);

        let poll1 = adapter.poll_incremental("team1", &found[0], None).unwrap();
        assert_eq!(poll1.events.len(), 2);
        assert_eq!(
            poll1.events[0].usage.as_ref().unwrap().dedup_key,
            poll1.events[1].usage.as_ref().unwrap().dedup_key
        );

        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&session_file)
            .unwrap();
        writeln!(f, r#","timestamp":"2026-12-14T10:00:02Z","sessionId":"sess-123","message":{{"role":"user","content":"next"}}}}"#).unwrap();

        let poll2 = adapter
            .poll_incremental("team1", &found[0], poll1.next_checkpoint.as_ref())
            .unwrap();
        assert_eq!(poll2.events.len(), 1);
        assert_eq!(poll2.events[0].text_body, "next");
    }

    #[test]
    fn cursor_readonly_microbatch_and_vacuum_recovery() {
        let dir = tempdir().unwrap();
        let gdir = dir.path().join("globalStorage");
        std::fs::create_dir_all(&gdir).unwrap();
        let db_path = gdir.join("state.vscdb");

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
                 INSERT INTO cursorDiskKV(key, value) VALUES
                   ('composerData:c1', '{\"name\":\"fix bug\",\"createdAt\":1734170000000}'),
                   ('bubbleId:c1:b1', '{\"type\":1,\"text\":\"hello cursor\"}'),
                   ('agentKv:huge', '{\"blob\":\"skip me\"}');",
            )
            .unwrap();
        }

        let mut cfg = empty_cfg(dir.path());
        cfg.cursor_user_dir = Some(dir.path().to_path_buf());
        let adapter = CursorAdapter;
        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 1);

        let poll = adapter.poll_incremental("team1", &found[0], None).unwrap();
        assert_eq!(poll.events.len(), 1);
        assert_eq!(poll.sessions.len(), 1);
    }

    #[test]
    fn cline_snapshot_diff_captures_tool_use_and_incremental_append() {
        let dir = tempdir().unwrap();
        let task_dir = dir
            .path()
            .join("globalStorage/saoudrizwan.claude-dev/tasks/1734200001");
        std::fs::create_dir_all(&task_dir).unwrap();
        let hist = task_dir.join("api_conversation_history.json");

        let v1 = serde_json::json!([
            {"role": "user", "content": [{"type": "text", "text": "Fix the retry timeout"}]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu_1", "name": "read_file", "input": {"path": "src/retry.rs"}}
            ]}
        ]);
        std::fs::write(&hist, serde_json::to_string(&v1).unwrap()).unwrap();

        let mut cfg = empty_cfg(dir.path());
        cfg.vscode_user_dir = Some(dir.path().to_path_buf());
        let adapter = ClineAdapter;
        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].harness, HarnessKind::Cline);

        let poll1 = adapter.poll_incremental("team1", &found[0], None).unwrap();
        assert_eq!(poll1.events.len(), 2);
        assert_eq!(poll1.events[1].event_kind, EventKind::ToolCall);
        assert_eq!(poll1.events[1].files_touched.len(), 1);
        assert_eq!(poll1.events[1].files_touched[0].path_rel, "src/retry.rs");

        // why: incremental snapshot-diff should emit only newly appended blocks
        let v2 = serde_json::json!([
            {"role": "user", "content": [{"type": "text", "text": "Fix the retry timeout"}]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu_1", "name": "read_file", "input": {"path": "src/retry.rs"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_1", "is_error": true, "content": "ENOENT: src/retry.rs"}
            ]}
        ]);
        std::fs::write(&hist, serde_json::to_string(&v2).unwrap()).unwrap();

        let poll2 = adapter
            .poll_incremental("team1", &found[0], poll1.next_checkpoint.as_ref())
            .unwrap();
        assert_eq!(poll2.events.len(), 1);
        assert_eq!(poll2.events[0].event_kind, EventKind::Error);
        assert!(
            poll2.events[0]
                .tool_call
                .as_ref()
                .and_then(|t| t.error_fingerprint.as_ref())
                .is_some()
        );
    }

    #[test]
    fn pi_directed_tree_jsonl_preserves_parent_fork_lineage_and_usage() {
        let dir = tempdir().unwrap();
        let ses_dir = dir.path().join("sessions/--tmp-repo--");
        std::fs::create_dir_all(&ses_dir).unwrap();
        let file = ses_dir.join("2026-12-17_abc.jsonl");

        let l1 = r#"{"type":"session","id":"pi-ses-1","timestamp":"2026-12-17T10:00:00Z"}"#;
        let l2 = r#"{"type":"message","id":"n1","parentId":null,"timestamp":"2026-12-17T10:00:01Z","message":{"role":"user","content":[{"type":"text","text":"Benchmark the spool"}]}}"#;
        let l3 = r#"{"type":"message","id":"n2","parentId":"n1","timestamp":"2026-12-17T10:00:02Z","message":{"role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"text","text":"Running bench"}],"usage":{"input":120,"output":45,"cacheRead":300,"cost":{"total":0.0025}}}}"#;
        std::fs::write(&file, format!("{l1}\n{l2}\n{l3}\n")).unwrap();

        let mut cfg = empty_cfg(dir.path());
        cfg.pi_agent_dir = Some(dir.path().to_path_buf());
        let adapter = PiAdapter;
        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 1);

        let poll = adapter.poll_incremental("team1", &found[0], None).unwrap();
        assert_eq!(poll.events.len(), 3);
        assert_eq!(
            poll.events[2].parent_event_uid.as_deref(),
            Some(poll.events[1].event_uid.as_str())
        );
        let usage = poll.events[2].usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, 120);
        assert_eq!(usage.output_tokens, 45);
        assert_eq!(usage.cache_read_tokens, 300);
    }

    #[test]
    fn aider_explicit_workspace_root_parses_sessions_without_crawling_home() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("my-service");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(
            repo.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:acme/my-service.git\n",
        )
        .unwrap();
        let marker = concat!("<", "<<<<<< SEARCH");
        let sep = concat!("=", "======");
        let end_marker = concat!(">", ">>>>>> REPLACE");
        let md = format!(
            "# aider chat started at 2026-12-17 09:30:00\n\n\
             #### Add bounded spool cap  \n\n\
             src/spool.rs\n\
             {marker}\n\
             const CAP: usize = 0;\n\
             {sep}\n\
             const CAP: usize = 512;\n\
             {end_marker}\n\n\
             > Tokens: 2.5k sent, 25 received.  \n\
             > Applied edit to src/spool.rs  \n"
        );
        std::fs::write(repo.join(".aider.chat.history.md"), md).unwrap();

        let adapter = AiderAdapter;
        let cfg_empty = empty_cfg(dir.path());
        assert!(adapter.discover(&cfg_empty).is_empty());

        let mut cfg = empty_cfg(dir.path());
        cfg.workspace_roots = vec![repo];
        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].repo_slug.as_deref(),
            Some("github.com/acme/my-service")
        );

        let poll = adapter.poll_incremental("team1", &found[0], None).unwrap();
        assert_eq!(poll.sessions.len(), 1);
        assert_eq!(poll.events.len(), 3);
        assert_eq!(poll.events[0].event_kind, EventKind::UserMsg);
        assert_eq!(poll.events[1].event_kind, EventKind::AssistantMsg);
        assert_eq!(poll.events[2].files_touched.len(), 1);
        assert_eq!(poll.events[2].files_touched[0].path_rel, "src/spool.rs");
    }

    #[test]
    fn windsurf_files_are_reported_as_unsupported_and_not_read() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("abc.pb"), b"\xde\xad\xbe\xef").unwrap();
        let mut cfg = empty_cfg(dir.path());
        cfg.windsurf_dir = Some(dir.path().to_path_buf());
        let probe = WindsurfHonestProbe;
        let found = probe.discover(&cfg);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].tier, AdapterTier::Tier3UnsupportedPassive);
        assert!(found[0].note.contains("cannot read this format"));
        let poll = probe.poll_incremental("team1", &found[0], None).unwrap();
        assert!(poll.events.is_empty());
    }

    #[test]
    fn codex_rollout_discovery_and_monotonic_token_diff() {
        let dir = tempdir().unwrap();
        let ses_dir = dir.path().join("sessions/2026/12/21");
        std::fs::create_dir_all(&ses_dir).unwrap();
        let file = ses_dir.join("rollout-2026-12-21-abc.jsonl");

        let l1 = r#"{"timestamp":"2026-12-21T10:00:00Z","type":"event_msg","payload":{"type":"user_message","session_id":"cdx-1","message":"Run tests"}}"#;
        let l2 = r#"{"timestamp":"2026-12-21T10:00:01Z","type":"response_item","payload":{"type":"function_call","session_id":"cdx-1","name":"read_file","call_id":"call_1","arguments":"{\"path\":\"src/lib.rs\"}"}}"#;
        let l3 = r#"{"timestamp":"2026-12-21T10:00:02Z","type":"response_item","payload":{"type":"function_call_output","session_id":"cdx-1","call_id":"call_1","output":"Exit code: 1\nmissing file"}}"#;
        let l4 = r#"{"timestamp":"2026-12-21T10:00:03Z","type":"event_msg","payload":{"type":"token_count","session_id":"cdx-1","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":200,"reasoning_output_tokens":50}}}}"#;
        let l5 = r#"{"timestamp":"2026-12-21T10:00:04Z","type":"event_msg","payload":{"type":"token_count","session_id":"cdx-1","info":{"total_token_usage":{"input_tokens":1500,"cached_input_tokens":900,"cache_write_input_tokens":150,"output_tokens":320,"reasoning_output_tokens":75}}}}"#;
        std::fs::write(&file, format!("{l1}\n{l2}\n{l3}\n{l4}\n{l5}\n")).unwrap();

        let mut cfg = empty_cfg(dir.path());
        cfg.codex_home = Some(dir.path().to_path_buf());
        let adapter = CodexAdapter;
        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].harness, HarnessKind::Codex);

        let poll = adapter.poll_incremental("team1", &found[0], None).unwrap();
        assert_eq!(poll.sessions.len(), 1);
        assert_eq!(poll.events.len(), 5);
        assert_eq!(poll.events[1].files_touched[0].path_rel, "src/lib.rs");
        assert!(
            poll.events[2]
                .tool_call
                .as_ref()
                .unwrap()
                .error_fingerprint
                .is_some()
        );
        let u1 = poll.events[3].usage.as_ref().unwrap();
        assert_eq!(
            (
                u1.input_tokens,
                u1.cache_read_tokens,
                u1.output_tokens,
                u1.reasoning_tokens
            ),
            (400, 600, 200, 50)
        );
        let u2 = poll.events[4].usage.as_ref().unwrap();
        assert_eq!(
            (
                u2.input_tokens,
                u2.cache_read_tokens,
                u2.cache_write_tokens,
                u2.output_tokens,
                u2.reasoning_tokens
            ),
            (50, 300, 150, 120, 25)
        );
    }

    fn write_git_repo(root: &Path, name: &str) -> PathBuf {
        let repo = root.join(name);
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(
            repo.join(".git/config"),
            format!("[remote \"origin\"]\n\turl = git@github.com:acme/{name}.git\n"),
        )
        .unwrap();
        repo
    }

    fn append_lines(file: &Path, lines: &[String]) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    fn codex_line(sec: u32, top: &str, payload: serde_json::Value) -> String {
        let mut line = serde_json::json!({
            "timestamp": format!("2026-12-21T10:00:{sec:02}Z"),
            "type": top,
        });
        line["payload"] = payload;
        line.to_string()
    }

    fn codex_meta(id: &str, session_id: &str, cwd: &Path) -> String {
        codex_line(
            0,
            "session_meta",
            serde_json::json!({
                "id": id, "session_id": session_id, "cwd": cwd,
                "originator": "codex_cli_rs", "cli_version": "0.0.0"
            }),
        )
    }

    fn codex_tokens(sec: u32, input: i64) -> String {
        codex_line(
            sec,
            "event_msg",
            serde_json::json!({
                "type": "token_count",
                "info": {"total_token_usage": {"input_tokens": input, "output_tokens": input / 10}}
            }),
        )
    }

    fn codex_turn(sec: u32, cwd: &Path, input: i64) -> Vec<String> {
        vec![
            codex_line(
                sec,
                "turn_context",
                serde_json::json!({"cwd": cwd, "model": "gpt-test"}),
            ),
            codex_line(
                sec,
                "event_msg",
                serde_json::json!({"type": "user_message", "message": "run the tests"}),
            ),
            codex_line(
                sec,
                "response_item",
                serde_json::json!({"type": "reasoning", "id": format!("rs_{sec}"), "summary": []}),
            ),
            codex_line(
                sec,
                "response_item",
                serde_json::json!({"type": "function_call", "id": format!("fc_{sec}"),
                    "call_id": format!("call_{sec}"), "name": "shell", "arguments": "{}"}),
            ),
            codex_line(
                sec,
                "response_item",
                serde_json::json!({"type": "message", "id": format!("msg_{sec}"),
                    "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}),
            ),
            codex_tokens(sec, input),
        ]
    }

    fn codex_source(dir: &Path, lines: &[String]) -> DiscoveredSource {
        let ses_dir = dir.join("sessions/2026/12/21");
        std::fs::create_dir_all(&ses_dir).unwrap();
        append_lines(
            &ses_dir.join("rollout-2026-12-21T10-00-00-thread-1.jsonl"),
            lines,
        );
        let mut cfg = empty_cfg(dir);
        cfg.codex_home = Some(dir.to_path_buf());
        let mut found = CodexAdapter.discover(&cfg);
        assert_eq!(found.len(), 1);
        found.remove(0)
    }

    fn input_tokens(poll: &PollOutput) -> i64 {
        poll.events
            .iter()
            .filter_map(|e| e.usage.as_ref())
            .map(|u| u.input_tokens)
            .sum()
    }

    #[test]
    fn codex_one_rollout_file_is_one_session() {
        let dir = tempdir().unwrap();
        let repo = write_git_repo(dir.path(), "api");
        // why: subagents share the root's `session_id` and forks repeat their parent's meta, so only the first `id` counts
        let mut lines = vec![
            codex_meta("thread-1", "root-thread", &repo),
            codex_meta("parent-thread", "root-thread", &repo),
        ];
        lines.extend(codex_turn(1, &repo, 1000));
        lines.push(codex_line(
            2,
            "token_usage_record",
            serde_json::json!({"session_id": "root-thread"}),
        ));
        let src = codex_source(dir.path(), &lines);

        let poll = CodexAdapter.poll_incremental("t", &src, None).unwrap();
        assert_eq!(poll.sessions.len(), 1);
        let ses = &poll.sessions[0];
        assert_eq!(ses.external_session_id, "thread-1");
        assert_eq!(ses.primary_model.as_deref(), Some("gpt-test"));
        assert!(ses.cwd_hash.is_some());
        assert_eq!(ses.started_at.to_rfc3339(), "2026-12-21T10:00:00+00:00");
        assert_eq!(poll.events.len(), lines.len());
        assert!(poll.events.iter().all(|e| e.session_uid == ses.session_uid));
    }

    #[test]
    fn codex_helpers_and_forks_point_to_the_session_they_come_from() {
        let spawned =
            json!({"subagent": {"thread_spawn": {"parent_thread_id": "helper", "depth": 2}}});
        use tapekeep_schema::SessionLink::{Fork, SubAgent};
        for (extra, parent) in [
            (json!({"session_id": "own"}), None),
            (
                json!({"parent_thread_id": "helper"}),
                Some(("helper", SubAgent)),
            ),
            (json!({"source": spawned}), Some(("helper", SubAgent))),
            (
                json!({"session_id": "own", "forked_from_id": "old"}),
                Some(("old", Fork)),
            ),
            (
                json!({"forked_from_id": "root", "parent_thread_id": "helper"}),
                Some(("helper", SubAgent)),
            ),
            (
                json!({"source": {"subagent": "review"}}),
                Some(("root", SubAgent)),
            ),
        ] {
            let link = parent.map(|(_, link)| link);
            let parent = parent.map(|(id, _)| id);
            let dir = tempdir().unwrap();
            let repo = write_git_repo(dir.path(), "api");
            let mut meta: Value = serde_json::from_str(&codex_meta("own", "root", &repo)).unwrap();
            let fields = extra.as_object().unwrap().clone();
            meta["payload"].as_object_mut().unwrap().extend(fields);
            let mut lines = vec![meta.to_string(), codex_meta("other", "root", &repo)];
            lines.extend(codex_turn(1, &repo, 1000));
            let src = codex_source(dir.path(), &lines);
            let first = CodexAdapter.poll_incremental("t", &src, None).unwrap();
            let uid = |id| tapekeep_schema::derive_session_uid("t", HarnessKind::Codex, id);
            assert_eq!(first.sessions.len(), 1);
            assert_eq!(
                first.sessions[0].parent_session_uid,
                parent.map(uid),
                "{extra}"
            );
            assert_eq!(first.sessions[0].parent_link, link, "{extra}");

            append_lines(&src.path, &codex_turn(2, &repo, 1100));
            let second = CodexAdapter
                .poll_incremental("t", &src, first.next_checkpoint.as_ref())
                .unwrap();
            assert_eq!(second.sessions[0].parent_session_uid, parent.map(uid));
        }
    }

    #[test]
    fn codex_appended_lines_join_the_same_session() {
        let dir = tempdir().unwrap();
        let repo = write_git_repo(dir.path(), "api");
        let mut lines = vec![codex_meta("thread-1", "thread-1", &repo)];
        lines.extend(codex_turn(1, &repo, 1000));
        let src = codex_source(dir.path(), &lines);
        let first = CodexAdapter.poll_incremental("t", &src, None).unwrap();

        // why: the second read must not depend on a line that names the session, folder or model
        append_lines(&src.path, &codex_turn(2, &repo, 1100)[1..]);
        let second = CodexAdapter
            .poll_incremental("t", &src, first.next_checkpoint.as_ref())
            .unwrap();
        assert_eq!(second.events.len(), 5);
        assert_eq!(first.sessions, second.sessions);
    }

    fn codex_fork_meta(sec: u32, cwd: &Path) -> String {
        let mut meta: Value = serde_json::from_str(&codex_meta("fork", "fork", cwd)).unwrap();
        meta["payload"]["forked_from_id"] = json!("old");
        meta["payload"]["timestamp"] = json!(format!("2026-12-21T10:00:{sec:02}.500Z"));
        meta.to_string()
    }

    fn codex_turn_start(sec: u32) -> String {
        let at = "2026-12-21T10:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let started_at = at.timestamp() + i64::from(sec);
        codex_line(
            sec,
            "event_msg",
            json!({"type": "task_started", "started_at": started_at}),
        )
    }

    fn codex_tokens_with_last(sec: u32, total: i64, last: i64) -> String {
        let usage = |n: i64| json!({"input_tokens": n, "output_tokens": n / 10});
        codex_line(
            sec,
            "event_msg",
            json!({"type": "token_count", "info": {
                "total_token_usage": usage(total), "last_token_usage": usage(last)}}),
        )
    }

    fn kinds_and_tokens(lines: &[String]) -> (usize, usize, usize, i64) {
        let dir = tempdir().unwrap();
        let src = codex_source(dir.path(), lines);
        let poll = CodexAdapter.poll_incremental("t", &src, None).unwrap();
        assert_eq!(poll.events.len(), lines.len());
        let count = |kind| poll.events.iter().filter(|e| e.event_kind == kind).count();
        (
            count(EventKind::UserMsg),
            count(EventKind::AssistantMsg),
            count(EventKind::ToolCall),
            input_tokens(&poll),
        )
    }

    #[test]
    fn a_codex_fork_counts_only_what_is_new_in_it() {
        let dir = tempdir().unwrap();
        let repo = write_git_repo(dir.path(), "api");
        let turn = |sec, total, last| {
            let mut lines = vec![codex_turn_start(sec)];
            lines.extend(codex_turn(sec, &repo, total));
            lines.pop();
            lines.push(codex_tokens_with_last(sec, total, last));
            lines
        };

        let mut points_to_the_old_log = vec![codex_fork_meta(20, &repo)];
        points_to_the_old_log.extend(turn(30, 5300, 300));
        points_to_the_old_log.extend(turn(40, 5700, 400));
        assert_eq!(kinds_and_tokens(&points_to_the_old_log), (2, 2, 2, 700));

        for first_own_total in [5300, 300] {
            let mut has_a_copy = vec![codex_fork_meta(20, &repo), codex_meta("old", "old", &repo)];
            has_a_copy.extend(turn(1, 1000, 1000));
            has_a_copy.extend(turn(2, 5000, 4000));
            has_a_copy.extend(turn(30, first_own_total, 300));
            has_a_copy.extend(turn(40, first_own_total + 400, 400));
            assert_eq!(kinds_and_tokens(&has_a_copy), (2, 2, 2, 700));
        }
    }

    #[test]
    fn a_codex_fork_without_start_times_loses_nothing() {
        let dir = tempdir().unwrap();
        let repo = write_git_repo(dir.path(), "api");
        for start in [None, Some(json!({"type": "task_started"}))] {
            let mut lines = vec![codex_fork_meta(20, &repo), codex_meta("old", "old", &repo)];
            for sec in [1, 30] {
                lines.extend(start.clone().map(|s| codex_line(sec, "event_msg", s)));
                lines.extend(codex_turn(sec, &repo, i64::from(sec) * 100));
            }
            assert_eq!(kinds_and_tokens(&lines), (2, 2, 2, 3000));
        }
    }

    #[test]
    fn codex_tokens_add_up_to_the_final_total_over_several_reads() {
        let dir = tempdir().unwrap();
        let repo = write_git_repo(dir.path(), "api");
        let mut lines = vec![codex_meta("thread-1", "thread-1", &repo)];
        lines.extend(codex_turn(1, &repo, 1000));
        let src = codex_source(dir.path(), &lines);

        let mut cp = None;
        let mut per_read = Vec::new();
        for (sec, next_total) in [(2, Some(1100)), (3, Some(1200)), (4, None)] {
            let poll = CodexAdapter
                .poll_incremental("t", &src, cp.as_ref())
                .unwrap();
            per_read.push(input_tokens(&poll));
            cp = poll.next_checkpoint;
            if let Some(total) = next_total {
                append_lines(&src.path, &codex_turn(sec, &repo, total));
            }
        }
        assert_eq!(per_read, [1000, 100, 100]);

        // why: a replaced file is read from the top, so nothing may carry over from the old one
        std::fs::remove_file(&src.path).unwrap();
        append_lines(
            &src.path,
            &[
                codex_meta("thread-2", "thread-2", &repo),
                codex_tokens(1, 70),
            ],
        );
        let replaced = CodexAdapter
            .poll_incremental("t", &src, cp.as_ref())
            .unwrap();
        assert_eq!(input_tokens(&replaced), 70);
        assert_eq!(replaced.sessions[0].external_session_id, "thread-2");
    }

    #[test]
    fn codex_repo_is_the_starting_repo_on_every_read() {
        let dir = tempdir().unwrap();
        let api = write_git_repo(dir.path(), "api");
        let other = write_git_repo(dir.path(), "other");
        for (start, elsewhere, slug) in [
            (&api, &other, "github.com/acme/api"),
            (&other, &api, "github.com/acme/other"),
        ] {
            let home = tempdir().unwrap();
            let mut lines = vec![codex_meta("thread-1", "thread-1", start)];
            lines.extend(codex_turn(1, start, 1000));
            let src = codex_source(home.path(), &lines);
            let mut cp = None;
            for sec in 2..5 {
                let poll = CodexAdapter
                    .poll_incremental("t", &src, cp.as_ref())
                    .unwrap();
                // why: the allowlist matches on these slugs, so each read must name the starting repo and nothing else
                let slugs: Vec<_> = poll
                    .sessions
                    .iter()
                    .map(|s| s.repo_slug.as_deref())
                    .collect();
                assert_eq!(slugs, [Some(slug)], "read before second {sec}");
                cp = poll.next_checkpoint;
                append_lines(
                    &src.path,
                    &[
                        codex_line(
                            sec,
                            "event_msg",
                            serde_json::json!({"type": "exec_command_end", "cwd": elsewhere}),
                        ),
                        codex_line(
                            sec,
                            "turn_context",
                            serde_json::json!({"cwd": elsewhere, "model": "gpt-test"}),
                        ),
                        codex_tokens(sec, 1000 + i64::from(sec)),
                    ],
                );
            }
        }
    }

    #[test]
    fn codex_thread_that_enters_an_ignored_repo_is_held_back_from_then_on() {
        let dir = tempdir().unwrap();
        let api = write_git_repo(dir.path(), "api");
        let nda = write_git_repo(dir.path(), "nda");
        std::fs::write(nda.join(".traceignore"), "*\n").unwrap();
        let mut lines = vec![codex_meta("thread-1", "thread-1", &api)];
        lines.extend(codex_turn(1, &api, 1000));
        let src = codex_source(dir.path(), &lines);
        let mut cp = None;
        let mut kept = Vec::new();
        for (sec, cwd) in [(2, &nda), (3, &api), (4, &api)] {
            let mut poll = CodexAdapter
                .poll_incremental("t", &src, cp.as_ref())
                .unwrap();
            cp = poll.next_checkpoint.clone();
            poll.hold_back(&src, None);
            kept.push(poll.events.len());
            append_lines(&src.path, &codex_turn(sec, cwd, 1000));
        }
        assert_eq!(kept, [lines.len(), 0, 0]);
    }

    #[test]
    fn gemini_cli_session_json_discovery_and_snapshot_diff() {
        let dir = tempdir().unwrap();
        let chats = dir.path().join("tmp/proj-hash/chats");
        std::fs::create_dir_all(&chats).unwrap();
        let file = chats.join("session-2026-12-21.json");

        let snap1 = serde_json::json!({
            "sessionId": "gem-ses-1",
            "startTime": "2026-12-21T10:00:00Z",
            "model": "gemini-2.5-pro",
            "messages": [
                {"id": "m1", "type": "user", "timestamp": "2026-12-21T10:00:01Z", "content": "Explain WAL"},
                {"id": "m2", "type": "gemini", "timestamp": "2026-12-21T10:00:02Z", "model": "gemini-2.5-pro", "content": "WAL appends frames.", "tokens": {"input": 420, "output": 85, "cached": 300, "thoughts": 40}}
            ]
        });
        std::fs::write(&file, serde_json::to_string(&snap1).unwrap()).unwrap();

        let mut cfg = empty_cfg(dir.path());
        cfg.gemini_dir = Some(dir.path().to_path_buf());
        let adapter = GeminiCliAdapter;
        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].harness, HarnessKind::GeminiCli);

        let poll1 = adapter.poll_incremental("team1", &found[0], None).unwrap();
        assert_eq!(poll1.sessions.len(), 1);
        assert_eq!(poll1.events.len(), 2);
        let usage = poll1.events[1].usage.as_ref().unwrap();
        assert_eq!(
            (
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
                usage.reasoning_tokens
            ),
            (120, 85, 300, 40)
        );

        // why: unchanged snapshot must not emit duplicate events
        let poll_noop = adapter
            .poll_incremental("team1", &found[0], poll1.next_checkpoint.as_ref())
            .unwrap();
        assert!(poll_noop.events.is_empty());
    }

    #[test]
    fn cursor_and_goose_finish_a_backfill_longer_than_one_page() {
        let dir = tempdir().unwrap();
        let mut cfg = empty_cfg(dir.path());
        let cursor = dir.path().join("cursor");
        std::fs::create_dir_all(cursor.join("globalStorage")).unwrap();
        let goose = dir.path().join("goose");
        std::fs::create_dir_all(goose.join("sessions")).unwrap();
        let db = rusqlite::Connection::open(cursor.join("globalStorage/state.vscdb")).unwrap();
        db.execute_batch(
            r#"CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);
               WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 130)
               INSERT INTO cursorDiskKV SELECT 'bubbleId:c:' || i, '{"type":1,"text":"hi"}' FROM n;"#,
        )
        .unwrap();
        drop(db);
        let db = rusqlite::Connection::open(goose.join("sessions/sessions.db")).unwrap();
        db.execute_batch(
            r#"CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content_json TEXT);
               WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 130)
               INSERT INTO messages SELECT i, 's', 'user', '[{"type":"text","text":"hi"}]' FROM n;"#,
        )
        .unwrap();
        drop(db);
        cfg.cursor_user_dir = Some(cursor);
        cfg.goose_data_dir = Some(goose);
        for adapter in [&CursorAdapter as &dyn HarnessAdapter, &GooseAdapter] {
            let src = adapter.discover(&cfg).remove(0);
            let mut checkpoint = None;
            let mut seen = Vec::new();
            for _ in 0..3 {
                let out = adapter
                    .poll_incremental("t", &src, checkpoint.as_ref())
                    .unwrap();
                seen.push(out.events.len());
                checkpoint = out.next_checkpoint.or(checkpoint);
            }
            assert_eq!(seen, [128, 2, 0], "{:?}", adapter.kind());
        }
    }

    #[test]
    fn claude_defaults_to_standard_dir_and_supports_explicit_custom_dirs() {
        let home = tempdir().unwrap();
        let external = tempdir().unwrap();

        let default_proj = home.path().join(".claude/projects/-srv-repo");
        let unconfigured_sibling = home.path().join("claude-unlisted/projects/-srv-repo");
        let custom_work = external.path().join("claude-work/projects/-srv-other");
        let custom_personal = external.path().join("claude-personal/projects/-srv-side");

        for d in [
            &default_proj,
            &unconfigured_sibling,
            &custom_work,
            &custom_personal,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mk_line = |sid: &str, txt: &str| {
            format!(
                r#"{{"type":"user","uuid":"u-{sid}","timestamp":"2026-12-21T10:00:00Z","sessionId":"{sid}","message":{{"role":"user","content":"{txt}"}}}}"#
            )
        };
        std::fs::write(
            default_proj.join("s0.jsonl"),
            format!("{}\n", mk_line("s0", "default")),
        )
        .unwrap();
        std::fs::write(
            unconfigured_sibling.join("s1.jsonl"),
            format!("{}\n", mk_line("s1", "unlisted")),
        )
        .unwrap();
        std::fs::write(
            custom_work.join("s2.jsonl"),
            format!("{}\n", mk_line("s2", "work")),
        )
        .unwrap();
        std::fs::write(
            custom_personal.join("s3.jsonl"),
            format!("{}\n", mk_line("s3", "personal")),
        )
        .unwrap();

        let adapter = ClaudeCodeAdapter;

        // why: default discovery must stick strictly to ~/.claude without crawling arbitrary home dirs
        let cfg_default = empty_cfg(home.path());
        let found_default = adapter.discover(&cfg_default);
        assert_eq!(found_default.len(), 1);
        assert!(found_default[0].path.ends_with("s0.jsonl"));

        // why: user-configured extra folders are additive alongside the default folder
        let mut cfg = empty_cfg(home.path());
        cfg.add_harness_dir(HarnessKind::ClaudeCode, external.path().join("claude-work"));
        cfg.add_harness_dir(
            HarnessKind::ClaudeCode,
            external.path().join("claude-personal"),
        );

        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 3);
        let source_ids: HashSet<&str> = found.iter().map(|s| s.source_id.as_str()).collect();
        assert_eq!(source_ids.len(), 3);
        assert!(
            found
                .iter()
                .any(|s| s.note.contains("profile: claude-work"))
        );
        assert!(
            found
                .iter()
                .any(|s| s.note.contains("profile: claude-personal"))
        );
    }

    #[test]
    fn harness_inventory_lists_default_and_custom_locations_without_aider_default() {
        let home = tempdir().unwrap();
        let custom_root = tempdir().unwrap();
        let default_proj = home.path().join(".claude/projects/-srv-app");
        let custom_proj = custom_root.path().join("claude-work/projects/-srv-app");
        std::fs::create_dir_all(&default_proj).unwrap();
        std::fs::create_dir_all(&custom_proj).unwrap();
        std::fs::write(default_proj.join("a.jsonl"), "{}\n").unwrap();
        std::fs::write(custom_proj.join("b.jsonl"), "{}\n").unwrap();

        let mut cfg = empty_cfg(home.path());
        cfg.add_harness_dir(
            HarnessKind::ClaudeCode,
            custom_root.path().join("claude-work"),
        );
        let inv = inspect_harness_inventory(&cfg);
        assert!(
            !inv.iter().any(|i| i.harness == HarnessKind::Aider),
            "Aider must not appear in default harness inventory"
        );
        assert!(inv.iter().any(|i| i.harness == HarnessKind::Copilot));
        assert!(inv.iter().any(|i| i.harness == HarnessKind::Amp));
        assert!(inv.iter().any(|i| i.harness == HarnessKind::Goose));

        let claude = inv
            .iter()
            .find(|i| i.harness == HarnessKind::ClaudeCode)
            .expect("claude-code inventory entry");
        assert_eq!(claude.total_sources, 2);
        assert!(
            claude
                .locations
                .iter()
                .any(|l| l.origin == "default" && l.exists && l.source_count == 1)
        );
        assert!(
            claude
                .locations
                .iter()
                .any(|l| l.origin == "custom" && l.source_count == 1)
        );
        assert!(!claude.locations.iter().any(|l| l.origin == "sibling"));
    }

    #[test]
    fn cline_adapter_discovers_roo_code_kilo_code_and_kilo_sqlite() {
        let dir = tempdir().unwrap();
        let roo_task = dir
            .path()
            .join("Code/User/globalStorage/rooveterinaryinc.roo-cline/tasks/roo-1");
        let kilo_ext_task = dir
            .path()
            .join("Cursor/User/globalStorage/kilocode.kilo-code/tasks/kilo-1");
        let kilo_data = dir.path().join("kilo");
        std::fs::create_dir_all(&roo_task).unwrap();
        std::fs::create_dir_all(&kilo_ext_task).unwrap();
        std::fs::create_dir_all(&kilo_data).unwrap();

        let hist = serde_json::json!([
            {"role": "user", "content": [{"type": "text", "text": "Refactor SQLite pool"}]}
        ]);
        std::fs::write(
            roo_task.join("api_conversation_history.json"),
            serde_json::to_string(&hist).unwrap(),
        )
        .unwrap();
        std::fs::write(
            kilo_ext_task.join("api_conversation_history.json"),
            serde_json::to_string(&hist).unwrap(),
        )
        .unwrap();

        let kilo_db = kilo_data.join("kilo.db");
        {
            let conn = Connection::open(&kilo_db).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT NOT NULL, title TEXT NOT NULL, time_created INTEGER NOT NULL);
                 CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
                 CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
                 INSERT INTO message VALUES ('km1', 'ks-1', 1766311200000, 1766311200000, '{\"role\":\"user\"}');
                 INSERT INTO part VALUES ('kp1', 'km1', 'ks-1', 1766311200000, 1766311200000, '{\"type\":\"text\",\"text\":\"Audit CLI flags\"}');",
            )
            .unwrap();
        }

        let mut cfg = empty_cfg(dir.path());
        cfg.vscode_user_dir = Some(dir.path().join("Code/User"));
        cfg.cursor_user_dir = Some(dir.path().join("Cursor/User"));
        cfg.kilo_data_dir = Some(kilo_data);

        let adapter = ClineAdapter;
        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 3);
        let db_src = found.iter().find(|s| s.path == kilo_db).unwrap();
        let poll_db = adapter.poll_incremental("team1", db_src, None).unwrap();
        assert_eq!(poll_db.events.len(), 1);
        assert_eq!(poll_db.events[0].text_body, "Audit CLI flags");
    }

    #[test]
    fn amp_thread_json_discovery_and_incremental_snapshot_diff() {
        let dir = tempdir().unwrap();
        let threads = dir.path().join("threads");
        std::fs::create_dir_all(&threads).unwrap();
        let file = threads.join("T-01JAMPTHREAD.json");

        let v1 = serde_json::json!({
            "id": "T-01JAMPTHREAD",
            "title": "Optimize redactor prefilter",
            "created": 1766311200000i64,
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Speed up audit scan"}]},
                {"role": "assistant", "meta": {"model": "claude-sonnet-4-5", "usage": {"input_tokens": 900, "output_tokens": 180}}, "content": [
                    {"type": "tool_use", "id": "tu_1", "name": "edit_file", "input": {"path": "crates/tapekeep-redact/src/lib.rs"}}
                ]}
            ]
        });
        std::fs::write(&file, serde_json::to_string(&v1).unwrap()).unwrap();

        let mut cfg = empty_cfg(dir.path());
        cfg.amp_data_dir = Some(dir.path().to_path_buf());
        let adapter = AmpAdapter;
        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].harness, HarnessKind::Amp);

        let poll1 = adapter.poll_incremental("team1", &found[0], None).unwrap();
        assert_eq!(poll1.sessions.len(), 1);
        assert_eq!(
            poll1.sessions[0].title.as_deref(),
            Some("Optimize redactor prefilter")
        );
        assert_eq!(poll1.events.len(), 2);
        assert_eq!(
            poll1.events[1].files_touched[0].path_rel,
            "crates/tapekeep-redact/src/lib.rs"
        );
        assert_eq!(poll1.events[1].usage.as_ref().unwrap().input_tokens, 900);

        let v2 = serde_json::json!({
            "id": "T-01JAMPTHREAD",
            "title": "Optimize redactor prefilter",
            "created": 1766311200000i64,
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Speed up audit scan"}]},
                {"role": "assistant", "meta": {"model": "claude-sonnet-4-5"}, "content": [
                    {"type": "tool_use", "id": "tu_1", "name": "edit_file", "input": {"path": "crates/tapekeep-redact/src/lib.rs"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "toolUseID": "tu_1", "run": {"status": "error", "error": "patch failed"}}
                ]}
            ]
        });
        std::fs::write(&file, serde_json::to_string(&v2).unwrap()).unwrap();

        let poll2 = adapter
            .poll_incremental("team1", &found[0], poll1.next_checkpoint.as_ref())
            .unwrap();
        assert_eq!(poll2.events.len(), 1);
        assert_eq!(poll2.events[0].event_kind, EventKind::Error);
    }

    #[test]
    fn goose_sqlite_wal_and_legacy_jsonl_discovery_and_poll() {
        let dir = tempdir().unwrap();
        let sessions_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let db_path = sessions_dir.join("sessions.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE sessions (id TEXT PRIMARY KEY, description TEXT, working_dir TEXT);
                 CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, role TEXT NOT NULL, content_json TEXT NOT NULL, created_timestamp INTEGER NOT NULL);
                 INSERT INTO sessions(id, description, working_dir) VALUES ('g-1', 'Fix CI cache', '/tmp');
                 INSERT INTO messages(session_id, role, content_json, created_timestamp) VALUES
                   ('g-1', 'user', '[{\"type\":\"text\",\"text\":\"Inspect workflow\"}]', 1766311200),
                   ('g-1', 'assistant', '[{\"type\":\"toolRequest\",\"id\":\"tr1\",\"toolCall\":{\"status\":\"success\",\"value\":{\"name\":\"read_file\",\"arguments\":{\"path\":\"tests/gates.sh\"}}}}]', 1766311205);",
            )
            .unwrap();
        }

        let jsonl_path = sessions_dir.join("legacy-session.jsonl");
        let h = r#"{"description":"Legacy Goose run","working_dir":"/tmp","message_count":1}"#;
        let m = r#"{"id":"gm1","role":"user","created":1766311210,"content":[{"type":"toolResponse","id":"tr2","toolResult":{"status":"error","error":"command timed out"}}]}"#;
        std::fs::write(&jsonl_path, format!("{h}\n{m}\n")).unwrap();

        let mut cfg = empty_cfg(dir.path());
        cfg.goose_data_dir = Some(dir.path().to_path_buf());
        let adapter = GooseAdapter;
        let found = adapter.discover(&cfg);
        assert_eq!(found.len(), 2);

        let db_src = found.iter().find(|s| s.path == db_path).unwrap();
        let poll_db = adapter.poll_incremental("team1", db_src, None).unwrap();
        assert_eq!(poll_db.sessions.len(), 1);
        assert_eq!(poll_db.sessions[0].title.as_deref(), Some("Fix CI cache"));
        assert_eq!(poll_db.events.len(), 2);
        assert_eq!(
            poll_db.events[1].files_touched[0].path_rel,
            "tests/gates.sh"
        );

        let poll_db_noop = adapter
            .poll_incremental("team1", db_src, poll_db.next_checkpoint.as_ref())
            .unwrap();
        assert!(poll_db_noop.events.is_empty());

        let jsonl_src = found.iter().find(|s| s.path == jsonl_path).unwrap();
        let poll_jsonl = adapter.poll_incremental("team1", jsonl_src, None).unwrap();
        assert_eq!(poll_jsonl.events.len(), 2);
        assert_eq!(poll_jsonl.events[1].event_kind, EventKind::Error);
    }

    #[test]
    fn a_claude_code_sub_agent_names_the_agent_and_the_call_that_started_it() {
        let home = tempdir().unwrap();
        let project = home.path().join(".claude/projects/p");
        let agents = project.join("main/subagents");
        std::fs::create_dir_all(agents.join("workflows/wf_1")).unwrap();
        let line = |uuid: &str| {
            let line = json!({"type": "user", "uuid": uuid, "sessionId": "main",
                "timestamp": "2026-12-20T10:00:00.000Z", "message": {"role": "user", "content": uuid}});
            line.to_string()
        };
        append_lines(&project.join("main.jsonl"), &[line("u1")]);
        for log in [
            "agent-a1",
            "agent-b2",
            "agent-late",
            "workflows/wf_1/agent-w1",
        ] {
            append_lines(&agents.join(format!("{log}.jsonl")), &[line(log)]);
        }
        let meta = |log: &str, about: &str| {
            std::fs::write(agents.join(format!("{log}.meta.json")), about).unwrap();
        };
        meta(
            "agent-a1",
            r#"{"agentType": "Explore", "toolUseId": "toolu_1"}"#,
        );
        let nested = r#"{"agentType": "Explore", "toolUseId": "toolu_2", "parentAgentId": "a1"}"#;
        meta("agent-b2", nested);
        meta("agent-late", "{\"agentTy");
        meta(
            "workflows/wf_1/agent-w1",
            r#"{"agentType": "Explore", "inWorkflowRun": "wf_1"}"#,
        );

        let mut checkpoints = BTreeMap::new();
        let mut read = || {
            let mut found = BTreeMap::new();
            for src in ClaudeCodeAdapter.discover(&empty_cfg(home.path())) {
                let seen = checkpoints.get(&src.source_id);
                let out = ClaudeCodeAdapter.poll_incremental("t", &src, seen);
                let out = out.unwrap();
                if let Some(next) = out.next_checkpoint {
                    checkpoints.insert(src.source_id, next);
                }
                for ses in out.sessions {
                    let link = (ses.parent_session_uid, ses.parent_link, ses.parent_call_id);
                    found.insert(ses.external_session_id, link);
                }
            }
            found
        };
        let below = |id: &str, call: Option<&str>| {
            let parent = tapekeep_schema::derive_session_uid("t", HarnessKind::ClaudeCode, id);
            let link = Some(tapekeep_schema::SessionLink::SubAgent);
            (Some(parent), link, call.map(str::to_string))
        };
        let first = read();
        assert_eq!(first["main"], (None, None, None));
        assert_eq!(first["agent-a1"], below("main", Some("toolu_1")));
        assert_eq!(first["agent-b2"], below("agent-a1", Some("toolu_2")));
        assert_eq!(first["agent-late"], below("main", None));
        assert_eq!(first["agent-w1"], below("main", None));

        meta("agent-late", nested);
        append_lines(&agents.join("agent-late.jsonl"), &[line("more")]);
        assert_eq!(read()["agent-late"], below("agent-a1", Some("toolu_2")));
    }

    #[test]
    fn a_real_codex_helper_with_a_copy_of_its_chat_keeps_only_its_own_part() {
        let read = |log: &str| {
            let dir = tempdir().unwrap();
            let lines: Vec<String> = log.lines().map(str::to_string).collect();
            let src = codex_source(dir.path(), &lines);
            CodexAdapter.poll_incremental("t", &src, None).unwrap()
        };
        let chat = read(include_str!("../testdata/codex-0.179.0-v2-chat.jsonl"));
        let helper = read(include_str!("../testdata/codex-0.179.0-v2-helper.jsonl"));
        let [top, below] = [&chat, &helper].map(|out| &out.sessions[0]);
        assert_eq!(below.parent_session_uid.as_ref(), Some(&top.session_uid));
        assert_eq!(
            below.parent_link,
            Some(tapekeep_schema::SessionLink::SubAgent)
        );
        assert_eq!(below.title.as_deref(), Some("helper_8"));
        let calls = chat.events.iter().filter_map(|e| e.tool_call.as_ref());
        let started: Vec<_> = calls
            .filter_map(|c| Some((c.call_id.as_deref()?, c.started_session_uid.as_ref()?)))
            .collect();
        assert_eq!(started, [("call_spawn_8", &below.session_uid)]);
        let own = helper
            .events
            .iter()
            .filter(|e| e.event_kind != EventKind::Meta);
        let own: Vec<_> = own.map(|e| (e.event_kind, e.text_body.as_str())).collect();
        assert_eq!(
            own,
            [
                (EventKind::AssistantMsg, "Canned reply 10."),
                (EventKind::Usage, "")
            ]
        );
    }

    #[test]
    fn a_codex_log_names_the_helper_that_a_call_started() {
        let dir = tempdir().unwrap();
        let repo = write_git_repo(dir.path(), "api");
        let started = json!({"type": "item_completed", "thread_id": "thread-1", "item": {
            "type": "CollabAgentToolCall", "id": "call_1", "tool": "spawn_agent", "status": "completed",
            "sender_thread_id": "thread-1", "receiver_thread_ids": ["helper"]}});
        let mut waited = started.clone();
        waited["item"]["tool"] = json!("wait");
        waited["item"]["id"] = json!("call_2");
        let older = json!({"type": "function_call_output", "call_id": "call_3",
            "output": "{\"agent_id\":\"older-helper\",\"nickname\":\"Rook\"}"});
        let src = codex_source(
            dir.path(),
            &[
                codex_meta("thread-1", "thread-1", &repo),
                codex_line(1, "event_msg", started),
                codex_line(2, "event_msg", waited),
                codex_line(3, "response_item", older),
            ],
        );
        let out = CodexAdapter.poll_incremental("t", &src, None).unwrap();
        let calls = out.events.iter().filter_map(|e| e.tool_call.as_ref());
        let calls: Vec<_> = calls
            .map(|c| (c.call_id.as_deref(), c.started_session_uid.clone()))
            .collect();
        let uid = |id| {
            Some(tapekeep_schema::derive_session_uid(
                "t",
                HarnessKind::Codex,
                id,
            ))
        };
        assert_eq!(
            calls,
            [
                (Some("call_1"), uid("helper")),
                (Some("call_3"), uid("older-helper"))
            ]
        );
    }
}
