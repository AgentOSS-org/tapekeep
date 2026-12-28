use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tapekeep_harnesses::{DiscoveredSource, HeldChat, adapter_for};
use tapekeep_redact::TraceIgnore;
use tapekeep_schema::{EventRecord, SessionLink, SessionUpsert};
use tapekeep_spool::{Limits, Queue, SourceCheckpoint};
use url::Url;

use crate::collect::{is_plain_repo, leave_out_older, may_go, position_of_choice, readable_logs};
use crate::joining::{is_yes, team_of};
use crate::onboarding::CliError;
use crate::{ClientConfig, E_INVALID_INPUT, map_anyhow_error, quoting, same_server};

const COUNT_FOR: Duration = Duration::from_secs(10);
const NAMED_REPOS: usize = 5;
const MAX_READERS: usize = 8;
const MAX_PARENTS: usize = 8;

#[derive(clap::Args)]
pub(crate) struct ReposToSend {
    #[arg(
        long,
        help = "Restrict capture to explicit --allow-repo slugs only (default captures all repos while honoring .traceignore)"
    )]
    opt_in_only: bool,
    #[arg(
        long,
        help = "Explicit repo slug allowlist (repeatable, implies opt-in allowlist mode)"
    )]
    allow_repo: Vec<String>,
    #[arg(
        long,
        conflicts_with_all = ["opt_in_only", "allow_repo"],
        help = "Send the chats of every repo on this computer without asking first"
    )]
    all_repos: bool,
}

impl ReposToSend {
    pub fn are_named(&self) -> bool {
        self.all_repos || self.opt_in_only || !self.allow_repo.is_empty()
    }

    pub fn save_in(self, cfg: &mut ClientConfig) {
        cfg.capture_all_repos = !self.opt_in_only && self.allow_repo.is_empty();
        if !self.allow_repo.is_empty() {
            cfg.allowed_repos = self.allow_repo;
        }
    }
}

// why: old chats go to a team only after a yes, whichever command names the team
pub(crate) struct Sending {
    team: Option<String>,
    must_ask: bool,
    has_new_repos: bool,
    sent_already: Vec<String>,
}

#[derive(Default)]
pub(crate) struct OldChats {
    pub count: u64,
    pub line: Option<String>,
}

impl Sending {
    pub fn new(before: &ClientConfig, now: &ClientConfig, is_told: bool) -> Self {
        let team = team_of(now).map(str::to_string);
        let url = team.as_deref().and_then(|team| Url::parse(team).ok());
        let is_same = team_of(before)
            .zip(url)
            .is_some_and(|(old, new)| same_server(old, &new));
        let sent_already = match is_same {
            true => before.allowed_repos.clone(),
            false => Vec::new(),
        };
        // why: with a new border everything written until now stays here anyway
        let is_new_border = now.send_from != before.send_from;
        let sends_all_already = is_same && before.capture_all_repos;
        let may_send_more = team.is_some() && !is_new_border && !sends_all_already;
        let is_new = |repo: &String| !sent_already.contains(repo);
        let has_new_repos = now.capture_all_repos || now.allowed_repos.iter().any(is_new);
        Self {
            team,
            must_ask: may_send_more && now.capture_all_repos && !is_told,
            has_new_repos: may_send_more && has_new_repos,
            sent_already,
        }
    }

    pub fn needs_a_person(&self, has_person: bool) -> Result<(), CliError> {
        match &self.team {
            Some(team) if self.must_ask && !has_person => Err(needs_a_yes(team)),
            _ => Ok(()),
        }
    }

    pub fn ask(
        &self,
        cfg: &ClientConfig,
        ignore: &TraceIgnore,
        state_dir: &Path,
    ) -> Result<Option<OldChats>, CliError> {
        let Some(team) = self.team.as_deref().filter(|_| self.has_new_repos) else {
            return Ok(Some(OldChats::default()));
        };
        let mut unsent = Unsent::count(cfg, ignore, state_dir).map_err(map_anyhow_error)?;
        unsent.leave_out(&self.sent_already);
        // why: Amp's old chats stay here too when there is a border
        let has_amp = cfg.amp_chats == Some(true) && cfg.send_from.is_none();
        if self.must_ask {
            let asked = Asked {
                team,
                has_amp,
                has_read_token: cfg.read_token.is_some(),
            };
            let (mut keyboard, mut screen) = (io::stdin().lock(), io::stdout());
            if !may_send(&unsent, &asked, &mut keyboard, &mut screen)? {
                return Ok(None);
            }
        }
        Ok(Some(OldChats {
            count: unsent.total(),
            line: unsent.announce(team, has_amp).filter(|_| !self.must_ask),
        }))
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Unsent {
    chats: BTreeMap<Option<String>, u64>,
    left_out: u64,
    is_partial: bool,
}

type Position = Option<SourceCheckpoint>;

impl Unsent {
    // why: it reads like the collector, from the saved positions, but saves and sends nothing
    fn count(cfg: &ClientConfig, ignore: &TraceIgnore, state_dir: &Path) -> anyhow::Result<Self> {
        Self::count_within(COUNT_FOR, cfg, ignore, state_dir)
    }

    fn count_within(
        limit: Duration,
        cfg: &ClientConfig,
        ignore: &TraceIgnore,
        state_dir: &Path,
    ) -> anyhow::Result<Self> {
        Self::count_sources(limit, cfg, readable_logs(cfg, ignore), state_dir)
    }

    fn count_sources(
        limit: Duration,
        cfg: &ClientConfig,
        sources: Vec<DiscoveredSource>,
        state_dir: &Path,
    ) -> anyhow::Result<Self> {
        let end = Instant::now() + limit;
        let mut logs: Vec<(DiscoveredSource, Position)> = Vec::new();
        let queue = match state_dir.join("client.db").exists() {
            true => Some(Queue::open(state_dir, Limits::default())?),
            false => None,
        };
        let imported = match &queue {
            Some(queue) => queue.imported_session_ids()?,
            None => Vec::new(),
        };
        for log in sources {
            if imported.iter().any(|id| log.is_log_of(id)) {
                continue;
            }
            let mut position = None;
            if let Some(queue) = &queue {
                let own = position_of_choice(&log.source_id, allowed_repos(cfg), cfg.send_from);
                position = own.map(|id| queue.position(&id)).transpose()?.flatten();
                if position.is_none() {
                    position = queue.position(&log.source_id)?;
                }
            }
            logs.push((log, position));
        }
        let mut waiting = Found::new();
        if let Some(queue) = &queue {
            queue.for_each_row_without_server(|mut batch| {
                batch.sessions.retain(|chat| may_go(cfg, chat));
                waiting.extend(chats_in(&batch.sessions, &batch.events));
            })?;
        }
        let next = AtomicUsize::new(0);
        let read = Mutex::new((waiting, Vec::new()));
        let readers = std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_READERS));
        std::thread::scope(|scope| {
            for _ in 0..readers {
                scope.spawn(|| {
                    while Instant::now() < end
                        && let Some((log, position)) =
                            logs.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        let (chats, held) = unsent_chats(cfg, log, position.clone(), end);
                        if let Ok(mut read) = read.lock() {
                            read.0.extend(chats);
                            read.1.extend(held);
                        }
                    }
                });
            }
        });
        let (found, held) = read.into_inner().unwrap_or_default();
        // why: with a border the old ones stay here for good, and a held chat doesn't say how old it is
        let left_out = match cfg.send_from {
            None => count_left_out(&held, &found),
            Some(_) => 0,
        };
        let mut unsent = Self {
            left_out,
            is_partial: Instant::now() >= end,
            ..Self::default()
        };
        for repo in main_chats(&found).into_values() {
            *unsent.chats.entry(repo).or_default() += 1;
        }
        Ok(unsent)
    }

    fn leave_out(&mut self, repos: &[String]) {
        self.chats
            .retain(|repo, _| repo.as_ref().is_none_or(|r| !repos.contains(r)));
    }

    fn announce(&self, team: &str, has_amp: bool) -> Option<String> {
        let total = self.total();
        if total == 0 {
            return None;
        }
        let repos = self.repos();
        let named: u64 = repos.iter().map(|(_, n)| n).sum();
        let mut parts: Vec<String> = repos
            .iter()
            .take(NAMED_REPOS)
            .map(|(repo, n)| format!("{n} of {}", repo.escape_debug()))
            .collect();
        if repos.len() == 1 && named == total {
            let repo = repos[0].0.escape_debug();
            parts = vec![format!("{total} older {} of {repo}", chats(total))];
        } else {
            let shown: u64 = repos.iter().take(NAMED_REPOS).map(|(_, n)| n).sum();
            if shown < total {
                parts.push(format!("{} of others", total - shown));
            }
            let list = parts.join(", ");
            parts = vec![format!("{total} older {} ({list})", chats(total))];
        }
        let at_least = if self.is_partial { "At least " } else { "" };
        let go = if total == 1 { "goes" } else { "go" };
        let amp = if has_amp {
            " Chats on Amp's server that belong there go too."
        } else {
            ""
        };
        Some(format!(
            "{at_least}{} {go} to {team} now. This can't be taken back.{amp}",
            parts.concat()
        ))
    }

    fn total(&self) -> u64 {
        self.chats.values().sum()
    }

    fn repos(&self) -> Vec<(&str, u64)> {
        let named = self
            .chats
            .iter()
            .filter_map(|(repo, n)| Some((repo.as_deref()?, *n)));
        let mut repos: Vec<_> = named.collect();
        repos.sort_by_key(|(repo, n)| (std::cmp::Reverse(*n), *repo));
        repos
    }

    fn table(&self) -> String {
        let repos = self.repos();
        let (named, others) = repos.split_at(repos.len().min(NAMED_REPOS));
        let mut rows: Vec<(String, u64, &str)> = named
            .iter()
            .map(|(repo, n)| (repo.escape_debug().to_string(), *n, ""))
            .collect();
        if !others.is_empty() {
            let word = if others.len() == 1 { "repo" } else { "repos" };
            let chats = others.iter().map(|(_, n)| n).sum();
            rows.push((format!("{} other {word}", others.len()), chats, ""));
        }
        if let Some(n) = self.chats.get(&None) {
            let who = ", only for you and people with the right to audit";
            rows.push(("in no repo".into(), *n, who));
        }
        let name_width = rows.iter().map(|r| r.0.chars().count()).max().unwrap_or(0);
        let width = rows
            .iter()
            .map(|r| r.1.to_string().len())
            .max()
            .unwrap_or(0);
        let lines = rows.iter().map(|(name, n, who)| {
            format!("  {name:name_width$}   {n:>width$} {}{who}\n", chats(*n))
        });
        lines.collect()
    }

    // why: without a border a chat goes to the team as soon as nothing leaves it out
    fn left_out_line(&self) -> String {
        let more = if self.total() == 0 { "" } else { " more" };
        let at_least = if self.is_partial { "At least " } else { "" };
        match self.left_out {
            0 => String::new(),
            1 => format!(
                "{at_least}1{more} chat is left out by a .traceignore. If you take it away later, it goes to the team too.\n"
            ),
            n => format!(
                "{at_least}{n}{more} chats are left out by a .traceignore. If you take it away later, they go to the team too.\n"
            ),
        }
    }

    fn question(&self, team: &str, has_amp: bool) -> String {
        let total = self.total();
        let left_out = self.left_out_line();
        let secrets = "Keys and passwords that Tapekeep recognizes are replaced before anything leaves this computer.";
        let amp = match has_amp {
            true => "Your chats on Amp's server are sent too.\n",
            false => "",
        };
        if total == 0 && !self.is_partial {
            let older = match has_amp {
                true => "No older chats from this computer are sent.",
                false => "No older chats are sent.",
            };
            return format!(
                "If you go on, your team at {team} can read every new chat on this computer, from every repo.\n\
                 {older} What was sent can't be taken back.\n\
                 {left_out}{amp}{secrets}\n\n\
                 Go on? [y/N] "
            );
        }
        let now = match (self.is_partial, total) {
            (true, n) => format!(
                "At least {n} {}, maybe from more repos, are sent now (there are too many to count them all quickly)",
                chats(n)
            ),
            (false, 1) => "This 1 chat is sent now".into(),
            (false, n) => format!("These {n} chats are sent now"),
        };
        format!(
            "If you go on, your team at {team} can read these chats:\n\n\
             {}\n\
             {now}, and new chats from every repo from now on. This can't be taken back.\n\
             {left_out}{amp}{secrets}\n\n\
             Send them? [y/N] ",
            self.table()
        )
    }
}

fn chats(n: u64) -> &'static str {
    if n == 1 { "chat" } else { "chats" }
}

struct FoundChat {
    repo: Option<String>,
    parent: Option<String>,
}

type Found = HashMap<String, FoundChat>;

fn allowed_repos(cfg: &ClientConfig) -> Option<&[String]> {
    (!cfg.capture_all_repos).then_some(cfg.allowed_repos.as_slice())
}

// why: a sub-agent has a log of its own, and is sent even if everything of its chat is sent already
fn main_chats(found: &Found) -> HashMap<&str, Option<String>> {
    let mut chats = HashMap::new();
    for (id, chat) in found {
        let (mut top, mut repo) = (id.as_str(), &chat.repo);
        let mut parent = chat.parent.as_deref();
        for _ in 0..MAX_PARENTS {
            let Some(id) = parent else { break };
            top = id;
            let known = found.get(id);
            repo = known.map_or(repo, |chat| &chat.repo);
            parent = known.and_then(|chat| chat.parent.as_deref());
        }
        chats.insert(top, repo.clone());
    }
    chats
}

// why: like everywhere else, a chat and the helpers it started count as one
fn count_left_out(held: &[HeldChat], found: &Found) -> u64 {
    let ruled_out = held.iter().filter(|chat| chat.is_ruled_out);
    let ids: HashSet<&str> = ruled_out.clone().map(|c| c.session_uid.as_str()).collect();
    let is_known = |id: &str| ids.contains(id) || found.contains_key(id);
    let alone = ruled_out.filter(|chat| {
        !found.contains_key(&chat.session_uid) && !chat.helper_of.as_deref().is_some_and(is_known)
    });
    let alone: HashSet<&str> = alone.map(|c| c.session_uid.as_str()).collect();
    alone.len() as u64
}

fn unsent_chats(
    cfg: &ClientConfig,
    log: &DiscoveredSource,
    mut position: Position,
    end: Instant,
) -> (Found, Vec<HeldChat>) {
    let (mut found, mut held) = (Found::new(), Vec::new());
    let Some(adapter) = adapter_for(log.harness) else {
        return (found, held);
    };
    let read = |from: &Position| adapter.poll_incremental(&cfg.namespace, log, from.as_ref());
    while let Ok(mut out) = read(&position) {
        let is_shared = log.is_shared_database();
        let is_later_part = position.is_some() && !is_shared;
        if is_later_part
            && !out.events.is_empty()
            && out.has_unknown_repo()
            && let Ok(from_start) = read(&None)
        {
            out.fill_unknown_repos(&from_start);
        }
        held.extend(out.held_chats());
        out.hold_back(log, allowed_repos(cfg));
        let _ = leave_out_older(&mut out, cfg.send_from, is_later_part, || read(&None));
        found.extend(chats_in(&out.sessions, &out.events));
        let after = out
            .next_checkpoint
            .filter(|cp| Some(cp) != position.as_ref());
        // why: the first part of a log names its chat and repo, only a database holds more of them
        let is_known = !is_shared && !found.is_empty();
        if is_known || !out.more || after.is_none() || Instant::now() >= end {
            break;
        }
        position = after;
    }
    (found, held)
}

fn chats_in(sessions: &[SessionUpsert], events: &[EventRecord]) -> Vec<(String, FoundChat)> {
    let with_events: HashSet<&str> = events.iter().map(|e| e.session_uid.as_str()).collect();
    sessions
        .iter()
        .filter(|s| with_events.contains(s.session_uid.as_str()))
        .map(|s| {
            let is_fork = s.parent_link == Some(SessionLink::Fork);
            let chat = FoundChat {
                repo: s.repo_slug.clone(),
                parent: s.parent_session_uid.clone().filter(|_| !is_fork),
            };
            (s.session_uid.clone(), chat)
        })
        .collect()
}

fn needs_a_yes(team: &str) -> CliError {
    CliError::new(
        E_INVALID_INPUT,
        format!(
            "this would send the chats of every repo on this computer to {team}, so it needs a clear yes. Nothing was sent."
        ),
        "Name the repos with `--allow-repo github.com/acme/api`, once for each, or pass `--all-repos` for all of them.",
    )
}

struct Asked<'a> {
    team: &'a str,
    has_amp: bool,
    has_read_token: bool,
}

fn may_send(
    unsent: &Unsent,
    asked: &Asked<'_>,
    keyboard: &mut dyn BufRead,
    screen: &mut dyn Write,
) -> Result<bool, CliError> {
    let question = unsent.question(asked.team, asked.has_amp);
    if is_yes(&question, keyboard, screen)? {
        return Ok(true);
    }
    let mut repos = unsent.repos().into_iter().map(|(repo, _)| repo);
    let repo = repos.find(|repo| is_plain_repo(repo));
    let repo = repo.unwrap_or("github.com/acme/api");
    let read_token = match asked.has_read_token {
        true => " --read-token <tk_rd_...>",
        false => "",
    };
    let _ = writeln!(
        screen,
        "\nNothing was sent, and nothing has changed.\n\
         To share only some repos, name each of them:\n  \
         tapekeep connect --url {} --token <tk_ing_...>{read_token} --allow-repo {repo}",
        quoting::command(&[asked.team])
    );
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEAM: &str = "https://traces.example.com";

    fn unsent(chats: &[(Option<&str>, u64)]) -> Unsent {
        Unsent {
            chats: chats
                .iter()
                .map(|(repo, n)| (repo.map(Into::into), *n))
                .collect(),
            ..Unsent::default()
        }
    }

    fn asked(unsent: &Unsent, typed: &str) -> (bool, String) {
        let asked = Asked {
            team: TEAM,
            has_amp: false,
            has_read_token: true,
        };
        let mut screen = Vec::new();
        let may = may_send(unsent, &asked, &mut typed.as_bytes(), &mut screen);
        (may.unwrap(), String::from_utf8(screen).unwrap())
    }

    #[test]
    fn the_question_names_the_five_largest_repos_and_the_rest_as_a_number() {
        let mut chats = vec![
            (Some("github.com/acme/shop"), 210),
            (Some("github.com/acme/api"), 96),
            (Some("github.com/kwalsh/dotfiles"), 41),
            (Some("github.com/acme/infra"), 12),
            (Some("github.com/kwalsh/taxes"), 4),
            (None, 71),
        ];
        chats.extend([(Some("github.com/a/1"), 3), (Some("github.com/a/2"), 1)]);
        let (may, screen) = asked(&unsent(&chats), "\n");
        assert!(!may);
        assert_eq!(
            screen,
            "If you go on, your team at https://traces.example.com can read these chats:\n\
             \n\
             \x20 github.com/acme/shop         210 chats\n\
             \x20 github.com/acme/api           96 chats\n\
             \x20 github.com/kwalsh/dotfiles    41 chats\n\
             \x20 github.com/acme/infra         12 chats\n\
             \x20 github.com/kwalsh/taxes        4 chats\n\
             \x20 2 other repos                  4 chats\n\
             \x20 in no repo                    71 chats, only for you and people with the right to audit\n\
             \n\
             These 438 chats are sent now, and new chats from every repo from now on. This can't be taken back.\n\
             Keys and passwords that Tapekeep recognizes are replaced before anything leaves this computer.\n\
             \n\
             Send them? [y/N] \n\
             Nothing was sent, and nothing has changed.\n\
             To share only some repos, name each of them:\n\
             \x20 tapekeep connect --url https://traces.example.com --token <tk_ing_...> --read-token <tk_rd_...> --allow-repo github.com/acme/shop\n"
        );
    }

    #[test]
    fn it_still_asks_when_no_older_chat_would_go() {
        let (may, screen) = asked(&Unsent::default(), "y\n");
        assert!(may);
        assert_eq!(
            screen,
            "If you go on, your team at https://traces.example.com can read every new chat on this computer, from every repo.\n\
             No older chats are sent. What was sent can't be taken back.\n\
             Keys and passwords that Tapekeep recognizes are replaced before anything leaves this computer.\n\
             \n\
             Go on? [y/N] "
        );
    }

    #[test]
    fn the_text_fits_one_chat_amp_and_a_count_that_was_stopped() {
        let one = unsent(&[(Some("github.com/acme/api"), 1)]);
        let said = one.question(TEAM, true);
        assert!(said.contains("api   1 chat\n\nThis 1 chat is sent now, and new"));
        assert!(said.contains("Your chats on Amp's server are sent too.\nKeys"));
        let mut some = unsent(&[(Some("github.com/acme/api"), 452)]);
        some.is_partial = true;
        let said = some.question(TEAM, false);
        assert!(said.contains("\nAt least 452 chats, maybe from more repos, are sent now (there"));
    }

    #[test]
    fn it_names_what_a_traceignore_leaves_out_only_when_there_is_something() {
        let mut some = unsent(&[(Some("github.com/acme/api"), 13)]);
        assert!(!some.question(TEAM, false).contains(".traceignore"));
        some.left_out = 4;
        assert!(some.question(TEAM, false).contains(
            "can't be taken back.\n4 more chats are left out by a .traceignore. If you take it away later, they go to the team too.\nKeys"
        ));
        some.is_partial = true;
        assert!(
            some.question(TEAM, false)
                .contains("\nAt least 4 more chats are left out")
        );
        let none = Unsent {
            left_out: 1,
            ..Unsent::default()
        };
        assert!(none.question(TEAM, false).contains(
            "\n1 chat is left out by a .traceignore. If you take it away later, it goes to the team too.\nKeys"
        ));
    }

    #[test]
    fn a_chat_that_is_left_out_counts_once_with_its_helpers() {
        let chat = |id: &str, helper_of: Option<&str>, is_ruled_out| HeldChat {
            path: "/work/.traceignore".into(),
            session_uid: id.into(),
            helper_of: helper_of.map(Into::into),
            is_ruled_out,
            folder: None,
        };
        let held = [
            chat("a", None, true),
            chat("a", None, true),
            chat("helper", Some("a"), true),
            chat("closed", None, false),
            chat("goes now", None, true),
            chat("helper of it", Some("goes now"), true),
        ];
        let goes = FoundChat {
            repo: None,
            parent: None,
        };
        let found = Found::from([("goes now".into(), goes)]);
        assert_eq!(count_left_out(&held, &found), 1);
    }

    #[test]
    fn a_repo_name_that_could_run_something_is_shown_but_not_put_into_the_command() {
        let odd = "x; echo \u{1b}[2J";
        let (_, screen) = asked(&unsent(&[(Some(odd), 3)]), "n\n");
        assert!(screen.contains(r"x; echo \u{1b}[2J   3 chats"), "{screen}");
        assert!(
            screen.ends_with("--allow-repo github.com/acme/api\n"),
            "{screen}"
        );
    }

    #[test]
    fn the_line_for_named_repos_gives_the_number_and_the_team() {
        let api = (Some("github.com/acme/api"), 12);
        let line = |chats: &[_], has_amp| unsent(chats).announce(TEAM, has_amp);
        assert_eq!(line(&[], true), None);
        assert_eq!(
            line(&[api], false).unwrap(),
            "12 older chats of github.com/acme/api go to https://traces.example.com now. This can't be taken back."
        );
        assert_eq!(
            line(&[(Some("github.com/acme/shop"), 1), api, (None, 3)], true).unwrap(),
            "16 older chats (12 of github.com/acme/api, 1 of github.com/acme/shop, 3 of others) go to https://traces.example.com now. This can't be taken back. Chats on Amp's server that belong there go too."
        );
        assert!(
            line(&[(Some("a/b"), 1)], false)
                .unwrap()
                .starts_with("1 older chat of a/b goes to")
        );
    }

    #[test]
    fn a_sub_agent_counts_with_its_chat_and_only_once() {
        let chat = |repo: Option<&str>, parent: Option<&str>| FoundChat {
            repo: repo.map(Into::into),
            parent: parent.map(Into::into),
        };
        let found = Found::from([
            ("main".into(), chat(Some("a/b"), None)),
            ("child".into(), chat(None, Some("main"))),
            ("grandchild".into(), chat(None, Some("child"))),
            ("alone".into(), chat(Some("a/c"), Some("sent before"))),
        ]);
        let expected = HashMap::from([
            ("main", Some("a/b".to_string())),
            ("sent before", Some("a/c".to_string())),
        ]);
        assert_eq!(main_chats(&found), expected);
    }

    #[test]
    fn count_sources_reads_several_logs_across_worker_threads() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("projects/-code-app");
        std::fs::create_dir_all(&proj).unwrap();
        for n in 0..8 {
            let line = serde_json::json!({
                "type": "user",
                "uuid": format!("u-{n}"),
                "timestamp": "2026-12-28T10:00:00Z",
                "sessionId": format!("sess-{n}"),
                "message": {"role": "user", "content": format!("hello {n}")}
            });
            std::fs::write(proj.join(format!("s{n}.jsonl")), format!("{line}\n")).unwrap();
        }
        let places = tapekeep_harnesses::DiscoveryConfig {
            home_dir: dir.path().to_path_buf(),
            claude_config_dir: Some(dir.path().to_path_buf()),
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
        let sources = crate::collect::logs_to_read(&places, &TraceIgnore::empty());
        assert_eq!(sources.len(), 8);
        let cfg = ClientConfig {
            capture_all_repos: true,
            ..ClientConfig::default()
        };
        let found =
            Unsent::count_sources(Duration::from_secs(10), &cfg, sources, dir.path()).unwrap();
        assert_eq!(found.total(), 8);
        assert!(!found.is_partial);
    }
}
