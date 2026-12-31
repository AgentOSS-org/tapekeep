use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Local, Utc};
use tapekeep_harnesses::{DiscoveredSource, harness_display_name};
use tapekeep_schema::prices::PRICES_AS_OF;
use tapekeep_schema::{BatchEnvelope, HarnessKind, PROTOCOL_HEADER, PROTOCOL_VERSION};
use tapekeep_spool::QueueStatus;

use crate::audit::{Expiry, Requests};
use crate::background::Recorder;
use crate::collect::{Collected, Progress, missing_from_archive, still_being_written};
use crate::{Client, open};

const A_TURN: Duration = Duration::from_millis(125);
const COLUMNS_FOR_THE_CASSETTE: usize = 60;
const WIDEST_TEXT: usize = 78;
const EXPIRY_WINDOW_DAYS: u64 = 7;
const SOONEST_ESTIMATE: Duration = Duration::from_secs(15);
const MARK: &str = "[REDACTED:";
const FIRST_IMPORT: &str = "local-archive.db.first-import";
const LAST_START: &str = "local-archive.db.last-start";
const CASSETTE_IS_SHOWN: &str = "TAPEKEEP_CASSETTE_IS_SHOWN";
const MOST_NEW_SESSIONS: usize = 100;

static SCREEN: Mutex<Option<Screen>> = Mutex::new(None);
static SAID: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static SILENCED: AtomicBool = AtomicBool::new(false);

/// Suppresses `first_run::say` and `first_run::tell` while an alternate-screen TUI owns the terminal.
pub(crate) struct SilenceGuard;

impl SilenceGuard {
    pub(crate) fn enter() -> Self {
        SILENCED.store(true, Ordering::Relaxed);
        Self
    }
}

impl Drop for SilenceGuard {
    fn drop(&mut self) {
        SILENCED.store(false, Ordering::Relaxed);
    }
}

fn screen() -> MutexGuard<'static, Option<Screen>> {
    SCREEN.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn say(line: &str) {
    if SILENCED.load(Ordering::Relaxed) {
        return;
    }
    match screen().as_mut() {
        Some(screen) => screen.print_above(line),
        None => eprintln!("{line}"),
    }
}

// why: `up` tries an unreadable log again every few seconds, and the same line each time would push the card away
pub(crate) fn say_once(line: &str) {
    let is_new = match lock(&SAID).as_mut() {
        Some(said) => said.insert(line.to_string()),
        None => true,
    };
    if is_new {
        say(line);
    }
}

static STDOUT_IS_JSON: AtomicBool = AtomicBool::new(false);

pub(crate) fn keep_stdout_for_json() {
    STDOUT_IS_JSON.store(true, Ordering::Relaxed);
}

pub(crate) fn tell(line: &str) {
    if SILENCED.load(Ordering::Relaxed) {
        return;
    }
    match screen().as_mut() {
        Some(screen) => screen.print_above(line),
        None if STDOUT_IS_JSON.load(Ordering::Relaxed) => eprintln!("{line}"),
        None => println!("{line}"),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Paint {
    Text,
    Tape,
    Good,
    Attention,
    Side,
}

#[derive(Clone, Copy)]
struct Style {
    has_symbols: bool,
    blue: &'static str,
}

impl Style {
    fn of_this_terminal(has_person: bool) -> Option<Self> {
        let set = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let term = set("TERM");
        let is_simple = match &term {
            Some(term) => term == "dumb",
            None => !cfg!(windows),
        };
        let is_plain = is_simple || set("NO_COLOR").is_some() || set("CI").is_some();
        if !has_person || is_plain || !io::stderr().is_terminal() || !understands_colours() {
            return None;
        }
        let has_symbols = if cfg!(windows) {
            set("WT_SESSION").is_some()
        } else {
            let locale = ["LC_ALL", "LC_CTYPE", "LANG"].into_iter().find_map(set);
            locale.map_or(cfg!(target_os = "macos"), |locale| {
                let locale = locale.to_ascii_lowercase();
                locale.contains("utf-8") || locale.contains("utf8")
            })
        };
        let has_all_colours = set("COLORTERM").is_some_and(|c| c == "truecolor" || c == "24bit");
        let blue = if has_all_colours || set("WT_SESSION").is_some() {
            "\x1b[38;2;32;89;238m"
        } else if term.is_some_and(|t| t.contains("256color")) {
            "\x1b[38;5;27m"
        } else {
            "\x1b[94m"
        };
        Some(Self { has_symbols, blue })
    }

    fn start_of(self, paint: Paint) -> &'static str {
        match paint {
            Paint::Text => "",
            Paint::Tape => self.blue,
            Paint::Good => "\x1b[32m",
            Paint::Attention => "\x1b[33m",
            Paint::Side => "\x1b[90m",
        }
    }

    fn good(self) -> (Paint, String) {
        let sign = if self.has_symbols { "✓ " } else { "ok " };
        (Paint::Good, sign.into())
    }
}

#[cfg(windows)]
fn understands_colours() -> bool {
    anstyle_query::windows::enable_ansi_colors() == Some(true)
}

#[cfg(not(windows))]
fn understands_colours() -> bool {
    true
}

type Line = Vec<(Paint, String)>;

fn plain(text: impl Into<String>) -> Line {
    vec![(Paint::Text, text.into())]
}

fn side(text: impl Into<String>) -> Line {
    vec![(Paint::Side, text.into())]
}

fn width(line: &Line) -> usize {
    line.iter().map(|(_, text)| text.chars().count()).sum()
}

fn cut(line: Line, columns: usize) -> Line {
    let mut left = columns;
    let mut out = Line::new();
    for (paint, text) in line {
        let text: String = text.chars().take(left).collect();
        left -= text.chars().count();
        out.push((paint, text));
    }
    out
}

fn wrap(sign: (Paint, String), text: &str, columns: usize) -> Vec<Line> {
    let indent = 2 + sign.1.chars().count();
    let room = columns.min(WIDEST_TEXT).saturating_sub(indent + 1).max(12);
    let mut rows = vec![String::new()];
    for word in text.split(' ') {
        let last = rows.len() - 1;
        let used = rows[last].chars().count();
        if used > 0 && used + 1 + word.chars().count() > room {
            rows.push(word.into());
        } else {
            if used > 0 {
                rows[last].push(' ');
            }
            rows[last].push_str(word);
        }
    }
    let mut lines: Vec<Line> = rows
        .into_iter()
        .map(|row| plain(format!("{}{row}", " ".repeat(indent))))
        .collect();
    let first = lines[0][0].1[indent..].to_string();
    lines[0] = vec![(Paint::Text, "  ".into()), sign, (Paint::Text, first)];
    lines
}

fn cassette(style: Style, turn: Option<usize>, (done, all): (u64, u64)) -> Vec<Line> {
    let version = format!("   tapekeep {}", env!("CARGO_PKG_VERSION"));
    let tape = tape(style, turn, (done, all));
    let slogan = "   local archive for your AI coding sessions";
    let edges = if style.has_symbols {
        ["  ╭───────────────╮", "  │  ", "  │", "  ╰──╲_________╱──╯"]
    } else {
        ["  .---------------.", "  | ", " |", "  '--\\_________/--'"]
    };
    let mut middle = plain(edges[1]);
    middle.extend(tape);
    middle.push((Paint::Text, format!("{}{version}", edges[2])));
    vec![
        plain(edges[0]),
        middle,
        vec![(Paint::Text, edges[3].into()), (Paint::Side, slogan.into())],
    ]
}

fn tape(style: Style, turn: Option<usize>, (done, all): (u64, u64)) -> Line {
    let (reels, still, cells, tape) = if style.has_symbols {
        (["◐", "◓", "◑", "◒"], "◉", 7_u64, ["━", "╌"])
    } else {
        (["(|)", "(/)", "(-)", "(\\)"], "(o)", 5, ["=", "-"])
    };
    let reel = turn.map_or(still, |n| reels[n % reels.len()]);
    let full = done.min(all) * cells / all.max(1);
    let full = usize::try_from(full).unwrap_or(0);
    let cells = usize::try_from(cells).unwrap_or(0);
    vec![
        (Paint::Tape, format!("{reel} {}", tape[0].repeat(full))),
        (Paint::Side, tape[1].repeat(cells - full)),
        (Paint::Tape, format!(" {reel}")),
    ]
}

fn size_of_the_window() -> (usize, usize) {
    match terminal_size::terminal_size() {
        Some((columns, rows)) if columns.0 > 0 && rows.0 > 0 => {
            (usize::from(columns.0), usize::from(rows.0))
        }
        _ => (80, 24),
    }
}

#[derive(Clone)]
enum Stage {
    Starting,
    Importing {
        progress: Option<Progress>,
        began: Instant,
    },
    Stopped,
}

struct Screen {
    style: Style,
    is_first: bool,
    stage: Stage,
    turn: usize,
    drawn: Vec<Line>,
}

impl Screen {
    fn new(style: Style, is_first: bool) -> Self {
        Self {
            style,
            is_first,
            stage: Stage::Starting,
            turn: 0,
            drawn: vec![Line::new(); usize::from(is_first)],
        }
    }

    fn status(&self) -> Vec<Line> {
        let (progress, began) = match &self.stage {
            Stage::Starting => return vec![plain("  Starting the archive on this computer")],
            Stage::Stopped => return Vec::new(),
            Stage::Importing { progress, began } => (progress, began),
        };
        let Some(p) = progress.filter(|p| p.done > 0) else {
            let what = if self.is_first {
                "  Reading your newest sessions first"
            } else {
                "  Looking for new sessions"
            };
            return vec![plain(what), Line::new()];
        };
        let read = format!("{} of {} session logs", number(p.done), number(p.logs));
        let read = if self.is_first {
            format!("  {read} imported, newest first")
        } else {
            format!("  {read} looked through")
        };
        let left = time_left(p.bytes_done, p.bytes, began.elapsed());
        vec![plain(read), side(left.unwrap_or_default())]
    }

    fn filled(&self) -> (u64, u64) {
        match &self.stage {
            Stage::Importing {
                progress: Some(p), ..
            } => (p.bytes_done, p.bytes),
            _ => (0, 1),
        }
    }

    fn picture(&self, columns: usize, rows: usize) -> Vec<Line> {
        let status = self.status();
        let turn = matches!(self.stage, Stage::Importing { .. }).then_some(self.turn);
        let mut lines = Vec::new();
        if self.is_first {
            if rows >= 5 {
                lines.push(Line::new());
            }
            let tape = tape(self.style, turn, self.filled());
            lines.extend(beside_the_tape(tape, status, columns));
        } else {
            if columns >= COLUMNS_FOR_THE_CASSETTE && rows >= status.len() + 7 {
                lines.push(Line::new());
                lines.extend(cassette(self.style, turn, self.filled()));
                lines.push(Line::new());
            }
            lines.extend(status);
        }
        lines
            .into_iter()
            .map(|line| cut(line, columns.saturating_sub(1)))
            .collect()
    }

    // why: a narrower window has broken the old lines into more rows or cut them, and a password above must never be lost
    fn back_to_the_top(&self, columns: usize) -> String {
        let rows: usize = self
            .drawn
            .iter()
            .map(|line| width(line).div_ceil(columns).max(1))
            .sum();
        let rows = if self.is_first {
            self.drawn.len()
        } else {
            rows
        };
        match rows {
            0 => "\r".into(),
            rows => format!("\x1b[{rows}A\r"),
        }
    }

    // why: the cursor always rests below the picture, so Ctrl+C at any moment leaves the terminal in order
    fn show(&mut self, above: &str, lines: Vec<Line>) {
        let (columns, _) = size_of_the_window();
        let mut out = String::from("\x1b[?2026h");
        out.push_str(&self.back_to_the_top(columns));
        for text in above.lines() {
            out.push_str(&format!("{text}\x1b[K\n"));
        }
        for line in &lines {
            for (paint, text) in line {
                match self.style.start_of(*paint) {
                    "" => out.push_str(text),
                    start => out.push_str(&format!("{start}{text}\x1b[0m")),
                }
            }
            out.push_str("\x1b[K\n");
        }
        out.push_str("\x1b[J\x1b[?2026l");
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
        self.drawn = lines;
    }

    fn draw(&mut self) {
        let (columns, rows) = size_of_the_window();
        let lines = self.picture(columns, rows);
        if lines != self.drawn {
            self.show("", lines);
        }
    }

    fn print_above(&mut self, text: &str) {
        let (columns, rows) = size_of_the_window();
        let lines = self.picture(columns, rows);
        self.show(text, lines);
    }
}

fn beside_the_tape(tape: Line, status: Vec<Line>, columns: usize) -> Vec<Line> {
    let widest = status.iter().map(width).max().unwrap_or(0);
    let room = 2 + width(&tape);
    if status.is_empty() || room + widest >= columns {
        return status;
    }
    let mut start = plain("  ");
    start.extend(tape);
    let below = std::iter::repeat_with(|| plain(" ".repeat(room)));
    std::iter::once(start)
        .chain(below)
        .zip(status)
        .map(|(mut line, text)| {
            line.extend(text);
            line
        })
        .collect()
}

fn found_lines(found: &[(String, String, String)], room: usize) -> Vec<Line> {
    if found.is_empty() {
        return vec![plain("  No coding agent sessions found yet")];
    }
    let shown = if found.len() > room {
        room.saturating_sub(1)
    } else {
        found.len()
    };
    let widest_name = found[..shown]
        .iter()
        .map(|(name, _, _)| name.chars().count())
        .max()
        .unwrap_or(0);
    let widest_num = found[..shown]
        .iter()
        .map(|(_, num, _)| num.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines = vec![plain("  Found on this computer")];
    for (name, num, unit) in &found[..shown] {
        lines.push(vec![
            (Paint::Text, format!("    {name:widest_name$}  ")),
            (Paint::Side, format!("{num:>widest_num$} {unit}")),
        ]);
    }
    if shown < found.len() {
        lines.push(side(format!("    and {} more", found.len() - shown)));
    }
    lines
}

fn count_by_tool(sources: &[DiscoveredSource]) -> Vec<(String, String, String)> {
    let mut tools: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for src in sources {
        let count = tools.entry(harness_display_name(src.harness)).or_default();
        if src.is_shared_database() {
            count.1 += 1;
        } else {
            count.0 += 1;
        }
    }
    let mut tools: Vec<_> = tools.into_iter().collect();
    tools.sort_by_key(|(_, (logs, databases))| std::cmp::Reverse((*logs, *databases)));
    let counted = |(name, (logs, databases)): (&str, (usize, usize))| {
        let (num, unit) = match (logs, databases) {
            (l, 0) => (number(l), if l == 1 { "log" } else { "logs" }.to_string()),
            (0, d) => (
                number(d),
                if d == 1 { "database" } else { "databases" }.to_string(),
            ),
            (l, d) => (
                number(l),
                format!(
                    "{}, {}",
                    if l == 1 { "log" } else { "logs" },
                    several(d, "database")
                ),
            ),
        };
        (name.to_string(), num, unit)
    };
    tools.into_iter().map(counted).collect()
}

pub(crate) fn number(n: usize) -> String {
    grouped(&n.to_string())
}

pub(crate) fn grouped(digits: &str) -> String {
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn several(n: usize, what: &str) -> String {
    format!("{} {what}{}", number(n), if n == 1 { "" } else { "s" })
}

fn time_left(done: u64, all: u64, took: Duration) -> Option<String> {
    let part = done as f64 / all.max(1) as f64;
    if took < SOONEST_ESTIMATE || part < 0.05 || part >= 1.0 {
        return None;
    }
    let minutes = took.mul_f64((1.0 - part) / part).as_secs().div_ceil(60);
    Some(match minutes {
        0 | 1 => "  About a minute left".into(),
        2..=90 => format!("  About {minutes} minutes left"),
        _ => format!("  About {} hours left", (minutes + 30) / 60),
    })
}

pub(crate) fn marks_before(batch: &BatchEnvelope) -> HashSet<String> {
    crate::audit::marks_before(&batch.events)
}

#[derive(Default)]
pub(crate) struct Facts {
    is_done: bool,
    requests: Requests,
    secrets: HashSet<String>,
    logs_with_secrets: HashSet<String>,
    expiring: BTreeMap<String, HashSet<String>>,
    sessions: HashSet<String>,
    tools: BTreeSet<&'static str>,
    newest: Option<(DateTime<Utc>, String)>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FactsSnapshot {
    pub sessions: usize,
    pub secrets: usize,
    pub cache_saved_usd: f64,
    pub words_to_try: Vec<String>,
}

impl Facts {
    pub(crate) fn snapshot(&self) -> FactsSnapshot {
        FactsSnapshot {
            sessions: self.sessions.len(),
            secrets: self.secrets.len(),
            cache_saved_usd: self.requests.cache_saved_usd(),
            words_to_try: self.words_to_try(),
        }
    }

    pub fn add(&mut self, src: &DiscoveredSource, before: &HashSet<String>, batch: &BatchEnvelope) {
        if self.is_done {
            return;
        }
        let is_known_to_audit = !src.source_id.starts_with("amp-server:");
        if is_known_to_audit {
            for ev in &batch.events {
                self.requests.add_event(src.harness, ev);
            }
        }
        let marks = crate::audit::secrets_masked_in(&batch.events, before);
        let credentials: Vec<_> = marks
            .iter()
            .filter(|mark| crate::audit::is_password_or_key(mark))
            .collect();
        if !credentials.is_empty() {
            self.logs_with_secrets.insert(src.source_id.clone());
        }
        self.secrets.extend(
            credentials
                .into_iter()
                .filter_map(|mark| mark.rsplit_once(':'))
                .map(|(_, tag)| tag.to_string()),
        );
        let expiry = Expiry {
            now_secs: since_1970(SystemTime::now()),
            within_days: EXPIRY_WINDOW_DAYS,
            retention_days: None,
        };
        let is_expiring =
            src.harness == HarnessKind::ClaudeCode && expiry.is_near(src) == Some(true);
        for ses in &batch.sessions {
            if ses.parent_session_uid.is_some() {
                continue;
            }
            self.tools.insert(harness_display_name(ses.harness));
            self.sessions.insert(ses.session_uid.clone());
            if is_expiring {
                let of_log = self.expiring.entry(src.source_id.clone()).or_default();
                of_log.insert(ses.session_uid.clone());
            }
            let title = ses.title.as_deref().unwrap_or_default();
            let is_newer = |(at, _): &(DateTime<Utc>, String)| ses.started_at > *at;
            if !title.is_empty() && self.newest.as_ref().is_none_or(is_newer) {
                self.newest = Some((ses.started_at, title.to_string()));
            }
        }
    }

    fn sentences(&self, unread: &HashSet<&str>) -> Vec<String> {
        let mut said = Vec::new();
        let kept: HashSet<&String> = self
            .expiring
            .iter()
            .filter(|(log, _)| !unread.contains(log.as_str()))
            .flat_map(|(_, sessions)| sessions)
            .collect();
        if !kept.is_empty() {
            let verb = if kept.len() == 1 { "is" } else { "are" };
            said.push(format!(
                "{} due to expire in {EXPIRY_WINDOW_DAYS} days {verb} now kept",
                several(kept.len(), "Claude Code session"),
            ));
        }
        if !self.secrets.is_empty() {
            let logs = self.logs_with_secrets.len();
            let place = if logs == 1 {
                "in 1 log (original untouched)".to_string()
            } else {
                format!("across {} logs (originals untouched)", number(logs))
            };
            said.push(format!(
                "{} masked {place}",
                several(self.secrets.len(), "secret"),
            ));
        }
        if let Some(saved) = dollars(self.requests.cache_saved_usd()) {
            said.push(format!(
                "~{saved} saved by prompt caching (API list prices, {PRICES_AS_OF})"
            ));
        }
        said
    }

    fn words_to_try(&self) -> Vec<String> {
        let title = self.newest.as_ref().map_or("", |(_, title)| title);
        words_to_try(title)
    }
}

pub(crate) fn dollars(usd: f64) -> Option<String> {
    if usd < 0.01 {
        None
    } else if usd < 100.0 {
        Some(format!("${usd:.2}"))
    } else {
        Some(format!("${}", grouped(&format!("{usd:.0}"))))
    }
}

const COMMON_WORDS: &[&str] = &[
    "about",
    "after",
    "again",
    "before",
    "being",
    "could",
    "every",
    "first",
    "hello",
    "implement",
    "local",
    "please",
    "should",
    "their",
    "there",
    "these",
    "thing",
    "things",
    "think",
    "this",
    "those",
    "where",
    "which",
    "while",
    "without",
    "would",
];

fn words_to_try(title: &str) -> Vec<String> {
    let title = title.split(MARK).next().unwrap_or_default();
    let mut words: Vec<&str> = title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 5 && w.chars().all(char::is_alphabetic))
        .filter(|w| !COMMON_WORDS.contains(&w.to_lowercase().as_str()))
        .collect();
    words.sort_by_key(|w| std::cmp::Reverse(w.chars().count()));
    words.into_iter().take(3).map(str::to_lowercase).collect()
}

fn since_1970(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn last_start(state_dir: &Path) -> Option<DateTime<Utc>> {
    let text = std::fs::read_to_string(state_dir.join(LAST_START)).ok()?;
    text.trim().parse().ok()
}

fn since(at: DateTime<Local>, now: DateTime<Local>) -> String {
    let days = (now.date_naive() - at.date_naive()).num_days();
    match days {
        ..=0 => format!("since {}", at.format("%H:%M")),
        1 => "since yesterday".into(),
        _ if at.year() == now.year() => format!("since {}", at.format("%-d %B")),
        _ => format!("since {}", at.format("%-d %B %Y")),
    }
}

pub(crate) fn first_import_begins(state_dir: &Path) {
    let _ = std::fs::write(state_dir.join(FIRST_IMPORT), "");
}

pub(crate) fn import_is_done(state_dir: &Path, began: DateTime<Utc>) {
    let _ = std::fs::remove_file(state_dir.join(FIRST_IMPORT));
    let _ = std::fs::write(state_dir.join(LAST_START), began.to_rfc3339());
}

pub(crate) struct Show {
    is_first: bool,
    is_resumed: bool,
    last_start: Option<DateTime<Utc>>,
    facts: Mutex<Facts>,
    to_open: Mutex<Option<String>>,
    opening: Mutex<Option<tokio::task::JoinHandle<bool>>>,
}

pub(crate) struct Finished<'a> {
    pub collected: Option<&'a Collected>,
    pub queue: &'a QueueStatus,
    pub notes: Vec<String>,
    pub http: &'a Client,
    pub url: &'a str,
    pub read_token: Option<&'a str>,
    pub recorder: Recorder,
    pub is_once: bool,
}

pub(crate) fn is_shown(has_person: bool) -> bool {
    Style::of_this_terminal(has_person).is_some()
}

// why: the first thing a person sees is what was found, and only then come the questions
pub(crate) fn introduce(has_person: bool, sources: &[DiscoveredSource]) {
    let Some(style) = Style::of_this_terminal(has_person) else {
        return;
    };
    let (columns, rows) = size_of_the_window();
    let mut lines = vec![Line::new()];
    let is_there = std::env::var_os(CASSETTE_IS_SHOWN).is_some_and(|v| v == "1");
    if !is_there && columns >= COLUMNS_FOR_THE_CASSETTE {
        lines.extend(cassette(style, None, (1, 1)));
        lines.push(Line::new());
    }
    let room = rows.saturating_sub(10).max(5);
    lines.extend(found_lines(&count_by_tool(sources), room));
    let mut screen = Screen::new(style, true);
    screen.drawn.clear();
    screen.show("", lines);
}

pub(crate) fn is_first(state_dir: &Path, db_path: &Path) -> bool {
    !db_path.exists() || state_dir.join(FIRST_IMPORT).exists()
}

impl Show {
    pub fn begin(has_person: bool, state_dir: &Path, is_new: bool) -> Option<Self> {
        let style = Style::of_this_terminal(has_person)?;
        let is_first = is_new || state_dir.join(FIRST_IMPORT).exists();
        *lock(&SAID) = Some(HashSet::new());
        let mut first = Screen::new(style, is_first);
        if !is_new {
            first.drawn.clear();
        }
        first.draw();
        *screen() = Some(first);
        let draws = std::thread::Builder::new().name("picture".into());
        let _ = draws.spawn(|| {
            loop {
                std::thread::sleep(A_TURN);
                match screen().as_mut() {
                    Some(screen) => {
                        screen.turn += 1;
                        screen.draw();
                    }
                    None => return,
                }
            }
        });
        Some(Self {
            is_first,
            is_resumed: is_first && !is_new,
            last_start: last_start(state_dir),
            facts: Mutex::default(),
            to_open: Mutex::new(None),
            opening: Mutex::new(None),
        })
    }

    pub fn facts(&self) -> &Mutex<Facts> {
        &self.facts
    }

    pub fn import_begins(&self, to_open: Option<String>) {
        *lock(&self.to_open) = to_open;
        if let Some(screen) = screen().as_mut() {
            screen.stage = Stage::Importing {
                progress: None,
                began: Instant::now(),
            };
        }
    }

    pub fn progress(&self, now: Progress) {
        if let Some(screen) = screen().as_mut()
            && let Stage::Importing { progress, .. } = &mut screen.stage
        {
            *progress = Some(now);
        }
        if now.done > 0 {
            self.open_once();
        }
    }

    fn open_once(&self) {
        if self.is_first
            && let Some(address) = lock(&self.to_open).take()
        {
            let open = move || open::show_in_browser(&address);
            *lock(&self.opening) = Some(tokio::task::spawn_blocking(open));
        }
    }

    pub async fn finish(&self, end: Finished<'_>) {
        self.open_once();
        let opening = lock(&self.opening).take();
        let is_open = match opening {
            Some(task) => task.await.unwrap_or(false),
            None => false,
        };
        let facts = std::mem::replace(
            &mut *lock(&self.facts),
            Facts {
                is_done: true,
                ..Facts::default()
            },
        );
        let word = match end.read_token {
            Some(token) if self.is_first => word_that_finds(&end, token, &facts).await,
            _ => None,
        };
        let new = match (end.read_token, self.last_start) {
            (Some(token), Some(last)) if !self.is_first => new_sessions(&end, token, last).await,
            _ => None,
        };
        let asked = FromArchive { word, new };
        let mut shown = screen();
        if let Some(mut screen) = shown.take() {
            let (columns, _) = size_of_the_window();
            let lines = card(screen.style, columns, self, &facts, &end, is_open, asked);
            screen.show("", lines);
        }
    }
}

impl Drop for Show {
    fn drop(&mut self) {
        if let Some(mut screen) = screen().take() {
            screen.stage = Stage::Stopped;
            screen.draw();
        }
    }
}

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn word_that_finds(end: &Finished<'_>, token: &str, facts: &Facts) -> Option<String> {
    for word in facts.words_to_try() {
        let found = ask_the_archive(end, token, &[("q", &word), ("limit", "1")]).await?;
        if !found.is_empty() {
            return Some(word);
        }
    }
    None
}

async fn ask_the_archive(
    end: &Finished<'_>,
    token: &str,
    what: &[(&str, &str)],
) -> Option<Vec<serde_json::Value>> {
    let mut url = url::Url::parse(&format!("{}/v1/sessions", end.url)).ok()?;
    url.query_pairs_mut().extend_pairs(what);
    let asked = end
        .http
        .get(url)
        .bearer_auth(token)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .timeout(Duration::from_secs(3));
    asked.send().await.ok()?.json().await.ok()
}

// why: `status` and the background service save sessions too, so only the archive knows all of them
async fn new_sessions(end: &Finished<'_>, token: &str, last: DateTime<Utc>) -> Option<usize> {
    let (since, limit) = (last.to_rfc3339(), MOST_NEW_SESSIONS.to_string());
    let what = [("since", &*since), ("kind", "main"), ("limit", &*limit)];
    let found = ask_the_archive(end, token, &what).await?;
    (found.len() < MOST_NEW_SESSIONS).then(|| started_after(&found, last))
}

fn started_after(sessions: &[serde_json::Value], last: DateTime<Utc>) -> usize {
    let started = |s: &serde_json::Value| s["started_at"].as_str()?.parse::<DateTime<Utc>>().ok();
    sessions
        .iter()
        .filter_map(started)
        .filter(|at| *at > last)
        .count()
}

struct FromArchive {
    word: Option<String>,
    new: Option<usize>,
}

fn card(
    style: Style,
    columns: usize,
    show: &Show,
    facts: &Facts,
    end: &Finished<'_>,
    is_open: bool,
    from_archive: FromArchive,
) -> Vec<Line> {
    let FromArchive { word, new } = from_archive;
    let (is_first, is_resumed) = (show.is_first, show.is_resumed);
    let mut lines = Vec::new();
    if is_first {
        lines.push(Line::new());
    } else if columns >= COLUMNS_FOR_THE_CASSETTE {
        lines.push(Line::new());
        lines.extend(cassette(style, None, (1, 1)));
        lines.push(Line::new());
    }
    let good = |text: &str| wrap(style.good(), text, columns);
    let attention = |text: &str| wrap((Paint::Attention, "! ".into()), text, columns);
    let errors = end.collected.map_or(&[][..], |c| &c.errors);
    let closed = end.collected.map_or(&[][..], |c| &c.closed);
    let is_all_there = end.queue.all_archived();

    if end.collected.is_none() {
        lines.extend(good("Tapekeep is recording on this computer already."));
    } else if is_resumed {
        // why: what an interrupted import had saved already is not in the facts of this one
        if is_all_there && errors.is_empty() && closed.is_empty() {
            lines.extend(good(
                "Everything found on this computer is in your archive.",
            ));
        }
    } else if is_all_there && is_first && !facts.sessions.is_empty() {
        let tools: Vec<&str> = facts.tools.iter().copied().collect();
        let count = several(facts.sessions.len(), "session");
        let summary = match tools.as_slice() {
            [] => format!("{count} archived"),
            [one] => format!("{count} archived from {one}"),
            many => format!("{count} archived across {} tools", many.len()),
        };
        lines.extend(good(&summary));
    } else if is_first && facts.sessions.is_empty() && errors.is_empty() && closed.is_empty() {
        lines.extend(good(
            "Archive ready. No sessions found yet; new ones will sync automatically.",
        ));
    } else if is_all_there && !is_first {
        let since_last = show
            .last_start
            .map(|last| since(last.with_timezone(&Local), Local::now()));
        lines.extend(good(&match (new, since_last) {
            (Some(0), Some(when)) if facts.sessions.is_empty() => {
                format!("No new sessions {when}.")
            }
            (Some(n @ 1..), Some(when)) => format!("{} {when}.", several(n, "new session")),
            _ => "Everything found on this computer is archived.".into(),
        }));
    }
    if is_all_there && is_first && !is_resumed {
        let unread = errors.iter().map(|e| e.source_id.as_str()).collect();
        for sentence in facts.sentences(&unread) {
            lines.extend(good(&sentence));
        }
    }
    let is_cut = end.queue.shortened_events > 0 || end.queue.dropped_events > 0;
    let mut notes = Vec::new();
    if !is_all_there || is_cut || !errors.is_empty() || !closed.is_empty() {
        let now = Utc::now().timestamp_millis();
        notes = missing_from_archive(end.queue, errors.len(), closed, now);
    }
    notes.extend(end.collected.and_then(|c| still_being_written(c.waiting)));
    notes.extend(end.notes.iter().cloned());
    let note_lines: Vec<&str> = notes
        .iter()
        .flat_map(|note| note.lines())
        .filter(|line| !line.trim().is_empty())
        .collect();
    if !note_lines.is_empty() {
        lines.push(Line::new());
    }
    for note in note_lines {
        match note.strip_prefix("  ") {
            Some(part) => lines.push(side(format!("    {part}"))),
            None if note.starts_with("everything") => lines.extend(good(note)),
            None => lines.extend(attention(note)),
        }
    }

    lines.push(Line::new());
    let named = |name: &str, what: String| {
        vec![(Paint::Side, format!("  {name:<9}  ")), (Paint::Text, what)]
    };
    let mut dashboard = named("Dashboard", format!("{}/sessions", end.url));
    if is_open {
        dashboard.push((Paint::Side, "  (opened in browser)".into()));
    }
    lines.push(dashboard);
    lines.push(named("MCP", format!("{}/mcp", end.url)));
    if let Some(word) = word {
        lines.push(named("Search", format!("tapekeep search {word}")));
    }
    lines.push(Line::new());
    let mut paragraph = |paint: Paint, text: &str| {
        for mut line in wrap((paint, String::new()), text, columns) {
            line.iter_mut().for_each(|part| part.0 = paint);
            lines.push(line);
        }
    };
    if end.recorder.is_in_background() {
        paragraph(
            Paint::Text,
            "Recording in the background. You can close this terminal.",
        );
        paragraph(Paint::Side, "Stop anytime: tapekeep down");
        if end.recorder.pid().is_some() {
            paragraph(Paint::Side, "After a restart of this computer: tapekeep up");
        }
    } else if end.recorder == Recorder::Elsewhere {
        paragraph(
            Paint::Text,
            "Already recording in another session. You can close this terminal.",
        );
    } else if end.is_once {
        paragraph(
            Paint::Text,
            "Archive server is running without a background recorder (stop with `tapekeep down`).",
        );
        paragraph(Paint::Side, "Start background recording: tapekeep up");
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapekeep_harnesses::AdapterTier;

    const SYMBOLS: Style = Style {
        has_symbols: true,
        blue: "",
    };
    const ASCII: Style = Style {
        has_symbols: false,
        blue: "",
    };

    fn text(lines: &[Line]) -> Vec<String> {
        let whole = |line: &Line| line.iter().map(|(_, text)| text.as_str()).collect();
        lines.iter().map(whole).collect()
    }

    fn importing(is_first: bool, done: usize, bytes_done: u64) -> Screen {
        let mut screen = Screen::new(SYMBOLS, is_first);
        screen.stage = Stage::Importing {
            progress: Some(Progress {
                done,
                logs: 1200,
                bytes_done,
                bytes: 100,
            }),
            began: Instant::now(),
        };
        screen
    }

    #[test]
    fn both_cassettes_are_straight_at_every_turn() {
        for style in [SYMBOLS, ASCII] {
            for (turn, done) in [(None, 1), (Some(0), 0), (Some(1), 1), (Some(3), 2)] {
                let lines = text(&cassette(style, turn, (done, 2)));
                let body = lines[1].split("   tapekeep").next().unwrap();
                assert_eq!(body.chars().count(), lines[0].chars().count(), "{lines:?}");
                assert!(lines[2].chars().count() > body.chars().count());
            }
        }
        assert!(text(&cassette(SYMBOLS, None, (1, 1)))[1].contains("◉ ━━━━━━━ ◉"));
        assert!(text(&cassette(ASCII, None, (1, 1)))[1].contains("(o) ===== (o)"));
    }

    #[test]
    fn the_picture_fits_into_every_window() {
        for is_first in [true, false] {
            let screen = importing(is_first, 120, 40);
            for columns in [1, 10, 30, 59, 60, 80, 200] {
                for rows in [1, 3, 6, 9, 12, 40] {
                    let lines = screen.picture(columns, rows);
                    let size = format!("{columns}x{rows}: {}", lines.len());
                    assert!(lines.iter().all(|line| width(line) < columns.max(2)));
                    assert!(lines.len() < rows.max(3), "{size}");
                    let has_cassette = text(&lines).iter().any(|line| line.contains('╭'));
                    let has_room = !is_first && columns >= COLUMNS_FOR_THE_CASSETTE && rows >= 9;
                    assert_eq!(has_cassette, has_room, "{size}");
                }
            }
        }
    }

    #[test]
    fn the_first_import_is_one_line_with_the_tape_in_it() {
        let screen = importing(true, 120, 40);
        let read = "120 of 1,200 session logs imported, newest first";
        let wide = format!("  ◐ ━━╌╌╌╌╌ ◐  {read}");
        assert_eq!(
            text(&screen.picture(80, 40)),
            ["", wide.as_str(), &" ".repeat(13)]
        );
        assert_eq!(text(&screen.picture(60, 40))[1], format!("  {read}"));
    }

    #[test]
    fn a_narrower_window_costs_no_line_above_the_first_import() {
        let mut screen = importing(true, 120, 40);
        screen.drawn = screen.picture(80, 40);
        assert_eq!(screen.drawn.len(), 3);
        for columns in [20, 50, 80] {
            assert_eq!(screen.back_to_the_top(columns), "\x1b[3A\r");
        }
    }

    #[test]
    fn a_long_list_of_tools_ends_with_the_number_of_the_others() {
        let found: Vec<_> = (0..9)
            .map(|n| (format!("Tool {n}"), "1".to_string(), "database".to_string()))
            .collect();
        let lines = text(&found_lines(&found, 4));
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], "  Found on this computer");
        assert_eq!(lines[1], "    Tool 0  1 database");
        assert_eq!(lines[4], "    and 6 more");
        assert_eq!(found_lines(&found, 9).len(), 10);
    }

    #[test]
    fn found_lines_right_aligns_counts() {
        let found = vec![
            (
                "Antigravity".to_string(),
                "830".to_string(),
                "logs".to_string(),
            ),
            (
                "Cursor".to_string(),
                "1".to_string(),
                "database".to_string(),
            ),
        ];
        let lines = text(&found_lines(&found, 10));
        assert_eq!(
            lines,
            [
                "  Found on this computer",
                "    Antigravity  830 logs",
                "    Cursor         1 database",
            ]
        );
    }

    #[test]
    fn the_estimate_waits_until_it_can_be_true() {
        let after = |secs, done| time_left(done, 100, Duration::from_secs(secs));
        assert_eq!(after(5, 50), None);
        assert_eq!(after(60, 2), None);
        assert_eq!(after(60, 100), None);
        assert_eq!(after(60, 90).unwrap(), "  About a minute left");
        assert_eq!(after(60, 25).unwrap(), "  About 3 minutes left");
        assert_eq!(after(600, 5).unwrap(), "  About 3 hours left");
    }

    #[test]
    fn a_word_to_try_is_one_that_nobody_has_to_quote() {
        assert_eq!(
            words_to_try("Fix the race in `retry-queue` before checkout, please"),
            ["checkout", "retry", "queue"]
        );
        assert!(words_to_try("[REDACTED:github_token:0a1b2c3d] is it").is_empty());
        assert!(words_to_try("").is_empty());
    }

    #[test]
    fn days_are_named_as_people_say_them() {
        let at = |text: &str| {
            let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
            naive.and_local_timezone(Local).unwrap()
        };
        let now = at("2026-12-22 21:05");
        assert_eq!(since(at("2026-12-22 08:30"), now), "since 08:30");
        assert_eq!(since(at("2026-12-21 23:59"), now), "since yesterday");
        assert_eq!(since(at("2026-12-01 12:00"), now), "since 1 December");
        assert_eq!(since(at("2025-12-31 12:00"), now), "since 31 December 2025");
    }

    #[test]
    fn long_sentences_break_between_words_and_stay_below_their_sign() {
        let lines = text(&wrap(SYMBOLS.good(), "one two three four five", 20));
        assert_eq!(lines, ["  ✓ one two three", "    four five"]);
        assert_eq!(text(&wrap(ASCII.good(), "one", 20)), ["  ok one"]);
    }

    fn log(harness: HarnessKind, id: &str) -> DiscoveredSource {
        DiscoveredSource {
            source_id: id.into(),
            harness,
            tier: AdapterTier::Tier1Verified,
            path: "/nowhere".into(),
            size_bytes: 1,
            note: String::new(),
            repo_slug: None,
        }
    }

    fn batch(texts: &[(&str, u64)], started: &[(&str, &str, Option<&str>)]) -> BatchEnvelope {
        let events: Vec<_> = texts
            .iter()
            .enumerate()
            .map(|(n, (text, redactions))| {
                serde_json::json!({
                    "event_uid": format!("e{n}"), "session_uid": "s", "seq_num": n,
                    "event_kind": "user_msg", "occurred_at": "2026-12-20T10:00:00Z",
                    "text_body": text, "files_touched": [], "redaction_count": redactions,
                    "raw_verbatim_json": format!("{{\"text\":\"{text}\"}}"),
                })
            })
            .collect();
        let sessions: Vec<_> = started
            .iter()
            .map(|(id, at, parent)| {
                serde_json::json!({
                    "session_uid": id, "harness": "claude-code", "external_session_id": id,
                    "parent_session_uid": parent, "title": format!("Title of {id}"),
                    "started_at": at,
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "schema_version": tapekeep_schema::WIRE_SCHEMA_VERSION, "client_id": "c",
            "host_label": "h", "sessions": sessions, "events": events,
            "redaction_proof": {"checked": true, "redactor_version": "", "ruleset_sha256": "",
                                "counts": {}},
        }))
        .unwrap()
    }

    #[test]
    fn a_key_counts_once_however_often_it_stands_in_the_logs() {
        let mut facts = Facts::default();
        let key = "key [REDACTED:github_token:0a1b2c3d]";
        let both = "[REDACTED:github_token:0a1b2c3d] [REDACTED:env_secret:0a1b2c3d] [REDACTED:jwt:99999999]";
        for (id, texts) in [("a", [(key, 2), ("none", 0)]), ("b", [(key, 2), (both, 4)])] {
            let log = log(HarnessKind::ClaudeCode, id);
            facts.add(&log, &HashSet::new(), &batch(&texts, &[]));
        }
        let old = batch(
            &[("an old mark [REDACTED:jwt:11111111] and a new key", 1)],
            &[],
        );
        let before = marks_before(&old);
        facts.add(&log(HarnessKind::ClaudeCode, "a"), &before, &old);
        let said = facts.sentences(&HashSet::new());
        assert_eq!(
            said,
            ["2 secrets masked across 2 logs (originals untouched)"]
        );
    }

    #[test]
    fn sub_agents_are_not_counted_as_sessions() {
        let mut facts = Facts { ..Facts::default() };
        let sessions = [
            ("old", "2026-12-20T10:00:00Z", None),
            ("new", "2026-12-20T13:00:00Z", None),
            ("helper", "2026-12-20T14:00:00Z", Some("new")),
        ];
        let log = log(HarnessKind::ClaudeCode, "a");
        for _ in 0..2 {
            facts.add(&log, &HashSet::new(), &batch(&[], &sessions));
        }
        assert_eq!(facts.sessions.len(), 2);
        assert_eq!(facts.newest.as_ref().unwrap().1, "Title of new");
        assert!(facts.sentences(&HashSet::new()).is_empty());
    }

    #[test]
    fn a_long_number_is_not_called_a_key() {
        let mut facts = Facts::default();
        let texts = "[REDACTED:credit_card:0a1b2c3d] [REDACTED:ssn:0a1b2c3d] [REDACTED:email:0a1b2c3d] [REDACTED:custom_mine:0a1b2c3d] [REDACTED:high_entropy_secret:11112222] [REDACTED:unknown:33334444]";
        let log = log(HarnessKind::ClaudeCode, "a");
        facts.add(&log, &HashSet::new(), &batch(&[(texts, 4)], &[]));
        assert!(facts.sentences(&HashSet::new()).is_empty());
        assert!(facts.logs_with_secrets.is_empty());
    }

    #[test]
    fn only_a_session_that_began_after_the_last_start_is_new() {
        let last = "2026-12-20T12:00:00Z".parse().unwrap();
        let list = ["2026-12-20T11:59:59Z", "2026-12-20T12:00:01Z", "no time"]
            .map(|at| serde_json::json!({"started_at": at}));
        assert_eq!(started_after(&list, last), 1);
    }

    #[test]
    fn a_log_that_was_not_read_to_its_end_is_not_called_kept() {
        let mut facts = Facts::default();
        for (log, session) in [("a", "s1"), ("b", "s2"), ("b", "s3")] {
            let of_log = facts.expiring.entry(log.into()).or_default();
            of_log.insert(session.into());
        }
        let said = |unread: &[&str]| facts.sentences(&unread.iter().copied().collect());
        assert!(said(&[])[0].starts_with("3 Claude Code sessions due to expire"));
        assert!(said(&["b"])[0].starts_with("1 Claude Code session due to expire"));
        assert!(said(&["b"])[0].ends_with("is now kept"));
        assert!(said(&["a", "b"]).is_empty());
    }

    #[test]
    fn card_skips_blank_note_lines_and_shows_dashboard_and_mcp() {
        let mut facts = Facts::default();
        facts.sessions.extend(["s1".into(), "s2".into()]);
        facts.tools.extend(["Antigravity", "Codex CLI"]);
        let show = Show {
            is_first: true,
            is_resumed: false,
            last_start: None,
            facts: Mutex::default(),
            to_open: Mutex::new(None),
            opening: Mutex::new(None),
        };
        let collected = Collected {
            logs: 2,
            events: 4,
            uploads: 1,
            waiting: 2,
            errors: Vec::new(),
            closed: Vec::new(),
            without_folder: Default::default(),
        };
        let queue = QueueStatus::default();
        let http = Client::new();
        let end = Finished {
            collected: Some(&collected),
            queue: &queue,
            notes: vec![
                "\nUnwatched Claude Code profiles: ~/.claude-3, ~/.claude-acc1\n  Add with: tapekeep harnesses add claude-code ~/.claude-3 ~/.claude-acc1".into(),
            ],
            http: &http,
            url: "http://127.0.0.1:7620",
            read_token: None,
            recorder: Recorder::Detached(7),
            is_once: false,
        };
        let lines = text(&card(
            SYMBOLS,
            80,
            &show,
            &facts,
            &end,
            true,
            FromArchive {
                word: Some("rewriting".into()),
                new: None,
            },
        ));
        assert!(
            !lines.iter().any(|l| l.trim() == "!"),
            "blank note line must not render stray '!': {lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("2 sessions archived across 2 tools")),
            "{lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l
                    .contains("Dashboard  http://127.0.0.1:7620/sessions  (opened in browser)")),
            "{lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("MCP        http://127.0.0.1:7620/mcp")),
            "{lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Search     tapekeep search rewriting")),
            "{lines:#?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("Username")),
            "footer should not repeat Username: {lines:#?}"
        );
        let last = lines.iter().rev().take(3).rev().map(String::as_str);
        assert_eq!(
            last.collect::<Vec<_>>(),
            [
                "  Recording in the background. You can close this terminal.",
                "  Stop anytime: tapekeep down",
                "  After a restart of this computer: tapekeep up",
            ]
        );
    }
}
