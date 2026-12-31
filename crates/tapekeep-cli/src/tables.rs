use std::io::{self, IsTerminal};

use serde_json::Value;

use crate::{failure_cells, format_failures_table, format_search_table, format_stats_report};
use crate::{how_to_inspect, session_cells};

const GREY: &str = "\x1b[90m";
const YELLOW: &str = "\x1b[33m";
const DEFAULT_COLUMNS: usize = 80;
const SHORTEST_TITLE: usize = 12;
const GOOD_TITLE: usize = 24;
const LONGEST_REPO: usize = 30;
const WIDEST_OF_TWO_LINES: usize = 100;
const SEARCH_NAMES: [&str; 8] = [
    "SESSION UID",
    "HARNESS",
    "DEV",
    "REPO",
    "EV",
    "ERR",
    "TOKENS",
    "TITLE",
];
const FAILURE_NAMES: [&str; 5] = ["COUNT", "HARNESS", "TOOL", "FINGERPRINT", "SAMPLE ERROR"];

pub(crate) struct Window {
    columns: usize,
    blue: &'static str,
}

impl Window {
    // why: scripts read these tables, so only a person in front of a real terminal gets another form
    pub fn of_a_person() -> Option<Self> {
        let set = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let term = set("TERM");
        let is_simple = match &term {
            Some(term) => term == "dumb",
            None => !cfg!(windows),
        };
        let is_plain = is_simple || set("NO_COLOR").is_some() || set("CI").is_some();
        if is_plain || !io::stdout().is_terminal() || !understands_colours() {
            return None;
        }
        let has_all_colours = set("COLORTERM").is_some_and(|c| c == "truecolor" || c == "24bit");
        let blue = if has_all_colours || set("WT_SESSION").is_some() {
            "\x1b[38;2;32;89;238m"
        } else if term.is_some_and(|t| t.contains("256color")) {
            "\x1b[38;5;27m"
        } else {
            "\x1b[94m"
        };
        let columns = terminal_size::terminal_size_of(io::stdout())
            .map(|(columns, _)| usize::from(columns.0))
            .filter(|columns| *columns > 0);
        Some(Self {
            columns: columns.unwrap_or(DEFAULT_COLUMNS),
            blue,
        })
    }

    pub fn search(&self, body: &Value, has_more: bool) -> String {
        let Some(rows) = body.as_array().filter(|rows| !rows.is_empty()) else {
            return for_reader(&format_search_table(body));
        };
        // why: some terminals go to the next line as soon as the last column is written
        let mut room = self.columns.saturating_sub(1);
        let names = SEARCH_NAMES.map(str::to_string);
        let cells = rows.iter().map(|row| session_cells(row).map(|c| clean(&c)));
        let cells: Vec<_> = std::iter::once(names).chain(cells).collect();
        let widest = |n: usize| cells.iter().map(|row| width(&row[n])).max().unwrap_or(0);
        let mut widths = [36, widest(1), widest(2), widest(3).min(LONGEST_REPO)];
        // why: the id has to stay whole for `tapekeep show`, so a narrow window gets two lines per session
        let before_title = widths.iter().sum::<usize>() + 5 + 4 + 7 + 8;
        let is_one_line = room >= before_title + GOOD_TITLE;
        if !is_one_line {
            // why: far from the title, nobody sees which numbers belong to it
            room = room.min(WIDEST_OF_TWO_LINES);
            let left = room.saturating_sub(widths[0] + widths[1] + widths[2] + 3);
            widths[3] = widths[3].min(left);
        }
        let mut out = String::new();
        for (n, row) in cells.iter().enumerate() {
            let [uid, _, _, _, events, errors, tokens, title] = row;
            let title = if title.is_empty() {
                "(untitled)"
            } else {
                title
            };
            let (id_colour, error_colour) = match errors.as_str() {
                _ if n == 0 => ("", ""),
                "0" => (self.blue, ""),
                _ => (self.blue, YELLOW),
            };
            let repo = cut_start(&row[3], widths[3]);
            let [harness, dev] = [1, 2].map(|n| pad(&row[n], widths[n]));
            let about = format!("{harness} {dev} {}", pad(&repo, widths[3]));
            let start = format!("{} {about}", pad(uid, widths[0]));
            let id = paint(id_colour, uid);
            let start = start.replacen(uid.as_str(), &id, 1);
            let numbers = format!("{events:>5} {errors:>4} {tokens:>7}");
            let shown_errors = paint(error_colour, &format!("{errors:>4}"));
            let shown_numbers = format!("{events:>5} {shown_errors} {tokens:>7}");
            let line = if is_one_line {
                let before = widths.iter().sum::<usize>() + 4 + numbers.len() + 2;
                let title = cut(title, room.saturating_sub(before));
                format!("{start} {shown_numbers}  {title}\n")
            } else {
                let title_room = room.saturating_sub(3 + numbers.len()).max(SHORTEST_TITLE);
                let title = pad(&cut(title, title_room), title_room);
                format!("{}\n  {title} {shown_numbers}\n", start.trim_end())
            };
            if n == 0 {
                out.push_str(&paint(GREY, &line));
                out.push_str(&format!("{}\n", paint(GREY, &"-".repeat(room))));
            } else {
                out.push_str(&line);
            }
        }
        out.push_str(&how_to_inspect(rows, has_more));
        out
    }

    pub fn failures(&self, body: &Value) -> String {
        let Some(rows) = body.as_array().filter(|rows| !rows.is_empty()) else {
            return for_reader(&format_failures_table(body));
        };
        let room = self.columns.saturating_sub(1);
        let names = FAILURE_NAMES.map(str::to_string);
        let cells = rows.iter().map(|row| failure_cells(row).map(|c| clean(&c)));
        let cells: Vec<_> = std::iter::once(names).chain(cells).collect();
        let widest = |n: usize| cells.iter().map(|row| width(&row[n])).max().unwrap_or(0);
        let widths = [widest(1).min(14), widest(2).min(18), widest(3).min(16)];
        let mut out = String::new();
        for (n, row) in cells.iter().enumerate() {
            let count = format!("{:>5}", row[0]);
            let about = [0, 1, 2].map(|n| pad(&cut(&row[n + 1], widths[n]), widths[n]));
            let before = count.len() + widths.iter().sum::<usize>() + 5;
            let sample = cut(&row[4], room.saturating_sub(before).max(SHORTEST_TITLE));
            let [harness, tool, fingerprint] = &about;
            if n == 0 {
                let names = format!("{count}  {harness} {tool} {fingerprint} {sample}\n");
                out.push_str(&paint(GREY, &names));
                out.push_str(&format!("{}\n", paint(GREY, &"-".repeat(room))));
                continue;
            }
            let (count, fingerprint) = (paint(YELLOW, &count), paint(GREY, fingerprint));
            out.push_str(&format!(
                "{count}  {harness} {tool} {fingerprint} {sample}\n"
            ));
        }
        out
    }

    pub fn stats(&self, body: &Value) -> String {
        let report = for_reader(&format_stats_report(body));
        let mut out = String::new();
        for (n, line) in report.lines().enumerate() {
            out.push_str(&match line.split_once(" : ") {
                _ if n == 0 => paint(self.blue, line),
                _ if n == 1 => paint(GREY, line),
                Some((name, value)) => format!("{} {value}", paint(GREY, &format!("{name} :"))),
                None => line.to_string(),
            });
            out.push('\n');
        }
        out
    }
}

fn paint(colour: &str, text: &str) -> String {
    if colour.is_empty() {
        return text.to_string();
    }
    let lines = text.split('\n').map(|line| match line {
        "" => String::new(),
        line => format!("{colour}{line}\x1b[0m"),
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn width_of(c: char) -> usize {
    match u32::from(c) {
        0x300..=0x36f | 0x200b..=0x200f | 0x2060 | 0xfe00..=0xfe0f | 0xfeff => 0,
        0x1100..=0x115f
        | 0x2e80..=0xa4cf
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe30..=0xfe6f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x1f300..=0x1faff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

pub(crate) fn width(text: &str) -> usize {
    text.chars().map(width_of).sum()
}

pub(crate) fn pad(text: &str, columns: usize) -> String {
    format!("{text}{}", " ".repeat(columns.saturating_sub(width(text))))
}

// why: a chat can hold what a web page said, and that must not steer the terminal or turn a line around
fn is_steering(c: char) -> bool {
    let turns_text =
        matches!(u32::from(c), 0x61c | 0x200e | 0x200f | 0x2028..=0x202e | 0x2066..=0x2069);
    c.is_control() || turns_text
}

// why: a pipe often ends in a terminal too, as in `| less -R`; scripts that need every byte have --json
pub(crate) fn for_reader(text: &str) -> String {
    let is_shown = |c: &char| matches!(*c, '\n' | '\t') || !is_steering(*c);
    text.chars().filter(is_shown).collect()
}

pub(crate) fn clean(text: &str) -> String {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    words.chars().filter(|c| !is_steering(*c)).collect()
}

fn cut(text: &str, columns: usize) -> String {
    if width(text) <= columns {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 1;
    for c in text.chars() {
        used += width_of(c);
        if used > columns {
            break;
        }
        out.push(c);
    }
    format!("{}…", out.trim_end())
}

// why: the end of `github.com/acme/api` says which repo it is
fn cut_start(text: &str, columns: usize) -> String {
    if width(text) <= columns {
        return text.to_string();
    }
    let backwards: String = text.chars().rev().collect();
    cut(&backwards, columns).chars().rev().collect()
}

#[cfg(windows)]
fn understands_colours() -> bool {
    anstyle_query::windows::enable_ansi_colors() == Some(true)
}

#[cfg(not(windows))]
fn understands_colours() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(columns: usize) -> Window {
        let blue = "\x1b[94m";
        Window { columns, blue }
    }

    fn without_colours(text: &str) -> String {
        let mut parts = text.split('\x1b');
        let first = parts.next().unwrap_or_default().to_string();
        let rest = parts.map(|p| p.split_once('m').unwrap().1);
        std::iter::once(first.as_str()).chain(rest).collect()
    }

    fn sessions() -> Value {
        let session = |uid: &str, title: &str| {
            serde_json::json!({
                "session_uid": format!("ses_{}", uid.repeat(32)), "harness": "claude-code-desktop",
                "actor_handle": "a-long-handle", "repo_slug": "github.com/acme/a-long-name",
                "event_count": 1_048_211, "error_count": 10_312, "input_tokens": 912_345_678,
                "title": title,
            })
        };
        serde_json::json!([
            session("a", &"Fix the parser and its tests ".repeat(9)),
            session("b", &"设置存档的速度".repeat(20)),
            session("c", "short \x1b[2J\x07 title"),
            { "session_uid": "ses_d" },
        ])
    }

    #[test]
    fn no_line_is_wider_than_the_window_and_every_id_is_whole() {
        let failures = serde_json::json!([{
            "occurrences": 12_345, "harness": "claude-code-desktop", "tool_name": "a".repeat(40),
            "error_fingerprint": "f".repeat(64), "sample_summary": "error: ".repeat(40),
        }]);
        for columns in [80, 81, 100, 112, 113, 120, 200] {
            let window = window(columns);
            for has_more in [false, true] {
                let search = without_colours(&window.search(&sessions(), has_more));
                let failures = without_colours(&window.failures(&failures));
                for line in search.lines().chain(failures.lines()) {
                    assert!(
                        width(line) < columns,
                        "{columns} (has_more={has_more}): {line}"
                    );
                }
                for uid in ["a", "b", "c"] {
                    assert!(search.contains(&format!("ses_{} ", uid.repeat(32))));
                }
                assert!(search.contains("acme/a-long-name"), "{columns}");
                for name in SEARCH_NAMES {
                    assert!(search.contains(name), "{columns}: {name}");
                }
                assert!(!search.contains('\x07') && !search.contains("\x1b[2J"));
            }
        }
    }

    #[test]
    fn what_a_chat_contains_does_not_steer_the_terminal_in_any_form() {
        let bad = "a\x1b]0;x\x07b\u{9b}2Jc\u{202e}d\u{2066}e\u{200f}f\x7f\u{8}";
        let sessions = serde_json::json!([
            { "session_uid": "ses_1", "title": bad, "harness": bad, "repo_slug": bad },
            { "session_uid": "ses_2", "title": "\u{202e}\x07" },
        ]);
        let failures = serde_json::json!([{ "tool_name": bad, "sample_summary": bad }]);
        let detail = serde_json::json!({
            "session": { "session_uid": "ses_1", "title": bad, "repo_slug": bad, "git_branch": bad },
            "files_touched": [[bad, "write"]],
            "events": [{ "event_kind": "user_msg", "text_body": bad, "raw_verbatim_json": bad }],
        });
        let plain = [
            format_search_table(&sessions),
            format_failures_table(&failures),
            crate::format_session_detail(&detail, true, true),
        ];
        let window = window(80);
        let fitted = [window.search(&sessions, false), window.failures(&failures)];
        assert!(fitted[0].contains("(untitled)"));
        let on_screen = plain.iter().map(|text| for_reader(text));
        for text in on_screen.chain(fitted.iter().map(|t| without_colours(t))) {
            assert!(!text.contains(|c| c != '\n' && is_steering(c)), "{text:?}");
            assert!(text.contains("b2Jcdef"), "{text:?}");
        }
    }

    #[test]
    fn escape_codes_lose_their_effect_and_lines_and_tabs_stay() {
        let clipboard = "\x1b]52;c;ZXZpbA==\x07";
        let red = "\x1b[31mred\x1b[0m";
        let text = format!("a\tb\n{clipboard}{red}\r\u{9d}x\u{9c}");
        assert_eq!(for_reader(&text), "a\tb\n]52;c;ZXZpbA==[31mred[0mx");
        assert_eq!(clean(&format!("a\nb {red}")), "a b [31mred[0m");

        let bad = format!("{clipboard}{red}\nSession : ses_fake");
        let sessions = serde_json::json!([{ "session_uid": "ses_1", "title": bad }]);
        let failures = serde_json::json!([{ "tool_name": bad, "sample_summary": bad }]);
        let detail = serde_json::json!({
            "session": { "session_uid": "ses_1", "title": bad, "primary_model": bad },
            "events": [{ "event_kind": "error", "tool_name": bad, "error_summary": bad }],
        });
        let detail = crate::format_session_detail(&detail, false, false);
        assert_eq!(detail.matches("\nSession : ").count(), 0, "{detail}");
        for text in [
            format_search_table(&sessions),
            format_failures_table(&failures),
            detail,
        ] {
            assert!(!text.contains(['\x1b', '\x07']), "{text:?}");
        }
    }

    #[test]
    fn a_wide_window_shows_more_of_the_title() {
        let title_at = |columns| {
            let table = without_colours(&window(columns).search(&sessions(), false));
            let row = table.lines().find(|l| l.contains("Fix the")).unwrap();
            row.matches("Fix the").count()
        };
        assert_eq!([title_at(80), title_at(140), title_at(200)], [2, 1, 3]);
    }

    #[test]
    fn colours_do_not_change_what_the_stats_say() {
        let stats = serde_json::json!({
            "session_count": 3, "error_count": 2, "by_harness": [["codex", 2]],
        });
        let shown = window(80).stats(&stats);
        assert!(shown.contains('\x1b'));
        assert_eq!(without_colours(&shown), format_stats_report(&stats));
    }
}
