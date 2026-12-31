use std::collections::BTreeMap;
use std::thread::JoinHandle;
use std::time::SystemTime;

use chrono::{DateTime, Datelike, Days, Local, NaiveDate};
use tapekeep_harnesses::{DiscoveryConfig, discover_all, harness_display_name};

use crate::audit::Expiry;
use crate::moment::{Key, Kit, Next, Rgb, Scene, Sheet, ease, installed_in, mix, whole};

pub(crate) const START: u8 = 10;
pub(crate) const NO_ROOM: u8 = 11;
pub(crate) const KIT: Kit = Kit {
    product: "tapekeep",
    font: include_bytes!("../assets/card-font.bin"),
};

const PAPER: Rgb = [13, 18, 32];
const INK: Rgb = [240, 243, 250];
const QUIET: Rgb = [134, 146, 172];
const BLUE: Rgb = [58, 112, 255];
const LABEL: Rgb = [244, 240, 228];
const TAPE: Rgb = [74, 50, 44];
const WEEKS: usize = 26;
const EXPIRES_WITHIN_DAYS: u64 = 7;
const SHORTEST_LOOK: f32 = 1.3;
const LONGEST_LINE: usize = 46;

#[derive(Default)]
struct Week {
    days: [usize; 7],
    tools: BTreeMap<&'static str, usize>,
}

struct Found {
    total: usize,
    tools: Vec<(&'static str, usize)>,
    weeks: Vec<Week>,
    monday: NaiveDate,
    first: Option<NaiveDate>,
    expiring: usize,
}

fn tool(name: &'static str) -> &'static str {
    name.split(" (").next().unwrap_or(name)
}

fn most(tools: &BTreeMap<&'static str, usize>) -> Vec<(&'static str, usize)> {
    let mut tools: Vec<_> = tools.iter().map(|(name, n)| (*name, *n)).collect();
    tools.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    tools
}

impl Found {
    // why: a file's date is enough for the card, so it is there at once however long the chats are
    fn look(cfg: &DiscoveryConfig) -> Self {
        let expiry = Expiry {
            now_secs: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            within_days: EXPIRES_WITHIN_DAYS,
            retention_days: None,
        };
        let logs = discover_all(cfg).sources.into_iter().filter_map(|src| {
            let changed = std::fs::metadata(&src.path).ok()?.modified().ok()?;
            let day = DateTime::<Local>::from(changed).date_naive();
            let is_near = expiry.is_near(&src).unwrap_or(false);
            Some((tool(harness_display_name(src.harness)), day, is_near))
        });
        Self::of(logs, Local::now().date_naive())
    }

    fn of(logs: impl Iterator<Item = (&'static str, NaiveDate, bool)>, today: NaiveDate) -> Self {
        let monday = today - Days::new(u64::from(today.weekday().num_days_from_monday()));
        let mut found = Self {
            total: 0,
            tools: Vec::new(),
            weeks: (0..WEEKS).map(|_| Week::default()).collect(),
            monday,
            first: None,
            expiring: 0,
        };
        let mut tools = BTreeMap::new();
        for (tool, day, is_near) in logs {
            found.total += 1;
            found.expiring += usize::from(is_near);
            found.first = Some(found.first.map_or(day, |first| first.min(day)));
            *tools.entry(tool).or_default() += 1;
            let start = day - Days::new(u64::from(day.weekday().num_days_from_monday()));
            let ago = usize::try_from((monday - start).num_weeks()).unwrap_or(0);
            if let Some(week) = (WEEKS - 1).checked_sub(ago).map(|i| &mut found.weeks[i]) {
                week.days[day.weekday().num_days_from_monday() as usize] += 1;
                *week.tools.entry(tool).or_default() += 1;
            }
        }
        found.tools = most(&tools);
        found
    }

    fn start_of(&self, week: usize) -> NaiveDate {
        let ago = u64::try_from(WEEKS - 1 - week).unwrap_or(0);
        self.monday - Days::new(7 * ago)
    }

    fn since(&self) -> String {
        match self.first {
            Some(day) if day.year() == self.monday.year() => day.format("%-d %B").to_string(),
            Some(day) => day.format("%-d %B %Y").to_string(),
            None => String::new(),
        }
    }
}

fn number(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub(crate) struct Hello {
    looking: Option<JoinHandle<Found>>,
    found: Option<Found>,
    installed: String,
    now: f32,
    found_at: f32,
    turned: f32,
    speed: f32,
    week: usize,
    has_rewound: bool,
    note: String,
    is_picture: bool,
}

impl Hello {
    pub fn new(cfg: DiscoveryConfig, installed_at: Option<u64>) -> Self {
        Self {
            looking: Some(std::thread::spawn(move || Found::look(&cfg))),
            found: None,
            installed: installed_in(installed_at),
            now: 0.0,
            found_at: 0.0,
            turned: 0.0,
            speed: 5.0,
            week: WEEKS - 1,
            has_rewound: false,
            note: String::new(),
            is_picture: false,
        }
    }

    fn take(&mut self) {
        if let Some(looking) = self.looking.take() {
            self.found = looking.join().ok();
            self.found_at = self.now;
        }
    }

    #[expect(clippy::cast_precision_loss, reason = "there are 26 weeks")]
    fn draw_cassette(&self, sheet: &mut Sheet) {
        let x = -48.0 * (1.0 - ease(self.now, 0.0, 0.6));
        let left = whole(x);
        let mut plate = |(l, t, r, b): (i32, i32, i32, i32), round: f32, ink: Rgb| {
            let area = (left + l, t, left + r, b);
            let (cx, cy) = (x + (l + r) as f32 / 2.0, (t + b) as f32 / 2.0);
            let (w, h) = ((r - l) as f32 / 2.0 - round, (b - t) as f32 / 2.0 - round);
            sheet.shape(area, ink, 1.0, |px, py| {
                let dx = ((px - cx).abs() - w).max(0.0);
                let dy = ((py - cy).abs() - h).max(0.0);
                dx.hypot(dy) - round
            });
        };
        plate((2, 4, 45, 29), 2.5, BLUE);
        plate((5, 6, 42, 24), 1.0, LABEL);
        plate((5, 11, 42, 12), 0.0, BLUE);
        plate((10, 14, 37, 22), 2.0, PAPER);
        plate((12, 26, 35, 29), 0.5, mix(BLUE, PAPER, 0.45));
        let wound = self.week as f32 / (WEEKS - 1) as f32;
        for (at, full) in [(17.0, 1.0 - wound), (30.0, wound)] {
            let (cx, cy) = (x + at, 18.0);
            let r = 3.0 + 3.0 * full;
            let room = (left + 11, 15, left + 36, 21);
            sheet.shape(room, TAPE, 1.0, |px, py| (px - cx).hypot(py - cy) - r);
            sheet.disc(cx, cy, 2.6, INK, 1.0);
            for tooth in 0..3_u8 {
                let angle = self.turned + f32::from(tooth) * std::f32::consts::TAU / 3.0;
                let end = (cx + angle.cos() * 2.2, cy + angle.sin() * 2.2);
                sheet.line((cx, cy), end, 0.9, PAPER, 1.0);
            }
        }
        if left == 0 {
            sheet.bold(7, 4, "A", BLUE);
            sheet.bold(10, 4, "MY AI CODING SESSIONS", PAPER);
        }
    }

    #[expect(clippy::cast_precision_loss, reason = "a rounded shade is enough")]
    fn draw_weeks(&self, sheet: &mut Sheet, found: &Found) {
        let since = self.now - self.found_at;
        let highest = found.weeks.iter().flat_map(|w| w.days).max().unwrap_or(1);
        let highest = (highest.max(1) as f32).ln_1p();
        let today = Local::now().date_naive();
        for (i, week) in found.weeks.iter().enumerate() {
            let shown = ease(since, 0.2 + i as f32 * 0.035, 0.3);
            let x = 49 + i32::try_from(i).unwrap_or(0);
            for (day, y) in (0_u64..).zip(18..25) {
                let n = week.days[usize::try_from(day).unwrap_or(0)];
                if found.start_of(i) + Days::new(day) > today {
                    continue;
                }
                let heat = if n == 0 {
                    0.12
                } else {
                    0.4 + 0.6 * (n as f32).ln_1p() / highest
                };
                let is_here = self.has_rewound && i == self.week;
                let ink = if is_here { [255, 196, 84] } else { BLUE };
                sheet.dot(x, y, ink, heat * shown);
            }
        }
        if self.has_rewound {
            let x = 49 + i32::try_from(self.week).unwrap_or(0);
            sheet.text(x, 13, "▲", [255, 196, 84]);
        } else if since > 1.0 {
            sheet.text(49, 13, "26 weeks", QUIET);
            sheet.right(75, 13, "today", QUIET);
        }
    }

    fn lines(&self, found: &Found) -> [String; 3] {
        if found.total == 0 {
            return [
                "The tape is empty, and ready to record.".into(),
                "Your next AI coding session is the first one.".into(),
                "Nothing leaves this computer.".into(),
            ];
        }
        let few = |tools: &[(&str, usize)]| {
            let mut line = String::new();
            for (name, n) in tools {
                let next = format!("{name} {}", number(*n));
                let dot = if line.is_empty() { "" } else { " · " };
                // why: a longer line would run into the AgentOSS name beside it
                if (line.chars().count() + dot.len() + next.len()) > LONGEST_LINE {
                    break;
                }
                line = line + dot + &next;
            }
            line
        };
        if self.has_rewound {
            let week = &found.weeks[self.week];
            let n: usize = week.days.iter().sum();
            let tools = most(&week.tools);
            return [
                format!("Week of {}", found.start_of(self.week).format("%-d %B")),
                match n {
                    0 => "No session log was last changed then.".into(),
                    1 => "1 session log".into(),
                    n => format!("{} session logs", number(n)),
                },
                few(&tools),
            ];
        }
        let last = match found.expiring {
            0 => "Counted on this computer. Nothing was uploaded.".into(),
            n => format!("Claude Code may delete {} within a week.", number(n)),
        };
        [
            "Your AI coding sessions, all on one tape.".into(),
            few(&found.tools),
            last,
        ]
    }
}

impl Scene for Hello {
    #[expect(clippy::cast_precision_loss, reason = "the count runs up to its end")]
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn draw(&mut self, seconds: f32) -> Sheet {
        let passed = (seconds - self.now).clamp(0.0, 0.2);
        self.now = seconds;
        let rest = if self.found.is_some() { 1.0 } else { 5.0 };
        self.speed += (rest - self.speed) * (passed * 1.4).min(1.0);
        self.turned += self.speed * passed;
        if seconds > SHORTEST_LOOK && self.looking.as_ref().is_some_and(JoinHandle::is_finished) {
            self.take();
        }

        let mut sheet = Sheet::new(PAPER);
        sheet.bold(2, 1, "tapekeep", BLUE);
        sheet.text(11, 1, env!("CARGO_PKG_VERSION"), QUIET);
        sheet.right(75, 1, &self.installed, QUIET);
        self.draw_cassette(&mut sheet);
        sheet.agentoss(INK, QUIET, PAPER);
        let Some(found) = &self.found else {
            sheet.bold(2, 16, "Looking for your AI coding sessions", INK);
            sheet.text(2, 17, "on this computer only", QUIET);
            return sheet;
        };
        let so_far = ease(self.now, self.found_at, 1.0);
        let count = (found.total as f32 * so_far).round() as usize;
        let count = if so_far >= 1.0 { found.total } else { count };
        sheet.big(49, 5, &number(count), INK);
        sheet.text(49, 6, "session logs", INK);
        if found.total > 0 {
            sheet.text(49, 7, &format!("since {}", found.since()), QUIET);
            self.draw_weeks(&mut sheet, found);
        }
        let [first, second, third] = self.lines(found);
        sheet.bold(2, 16, &first, INK);
        sheet.text(2, 17, &second, QUIET);
        let is_warning = !self.has_rewound && found.expiring > 0;
        let ink = if is_warning { [255, 196, 84] } else { QUIET };
        sheet.text(2, 18, &third, ink);
        if self.is_picture {
            sheet.bold(2, 19, "tapekeep.dev", BLUE);
        } else if !self.note.is_empty() {
            sheet.text(2, 19, &self.note, BLUE);
        } else if self.is_finished() {
            let mut at = 2;
            for (key, what) in [
                ("↵", "keep them"),
                ("←→", "rewind"),
                ("s", "save image"),
                ("c", "copy"),
            ] {
                sheet.bold(at, 19, key, BLUE);
                at += i32::try_from(key.chars().count()).unwrap_or(0) + 1;
                sheet.text(at, 19, what, INK);
                at += i32::try_from(what.len()).unwrap_or(0) + 2;
            }
        }
        sheet
    }

    fn press(&mut self, key: Key) -> Next {
        self.note.clear();
        match key {
            Key::Left => {
                self.week = self.week.saturating_sub(1);
                self.speed = -9.0;
                self.has_rewound = true;
            }
            Key::Right => {
                self.week = (self.week + 1).min(WEEKS - 1);
                self.speed = 9.0;
                self.has_rewound = true;
            }
            Key::Enter => return Next::Leave(START),
            Key::Char('q') => return Next::Leave(0),
            _ => {}
        }
        Next::Stay
    }

    fn finish(&mut self) {
        self.take();
        self.found_at = f32::MIN / 2.0;
    }

    fn is_finished(&self) -> bool {
        self.found.is_some() && self.now - self.found_at > 1.4
    }

    fn note(&mut self, text: String) {
        self.note = text;
    }

    fn picture(&mut self) -> Sheet {
        self.is_picture = true;
        let sheet = self.draw(self.now);
        self.is_picture = false;
        sheet
    }

    fn words(&self) -> String {
        const SHARED_WEEKS: usize = 10;
        let end = "tapekeep.dev · Powered by AgentOSS";
        let Some(found) = self.found.as_ref().filter(|f| f.total > 0) else {
            return format!("📼 My tape for AI coding sessions is ready to record.\n{end}");
        };
        let mut out = format!(
            "📼 {} AI coding sessions on my tape since {}\n",
            number(found.total),
            found.since()
        );
        for day in 0..7 {
            for week in &found.weeks[WEEKS - SHARED_WEEKS..] {
                out.push(match week.days[day] {
                    0 => '⬜',
                    1..=4 => '🟦',
                    _ => '🟪',
                });
            }
            out.push('\n');
        }
        out + end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap_or_default()
    }

    fn with(found: Found) -> Hello {
        Hello {
            looking: None,
            found: Some(found),
            installed: String::new(),
            now: 9.0,
            found_at: 0.0,
            turned: 0.0,
            speed: 0.0,
            week: WEEKS - 1,
            has_rewound: false,
            note: String::new(),
            is_picture: false,
        }
    }

    #[test]
    fn logs_land_in_their_week_and_rewinding_names_it() {
        let logs = [
            ("Claude Code", day(2026, 12, 23), false),
            ("Claude Code", day(2026, 12, 21), true),
            ("Codex CLI", day(2026, 12, 20), false),
            ("Codex CLI", day(2025, 1, 5), false),
        ];
        let found = Found::of(logs.into_iter(), day(2026, 12, 23));
        assert_eq!((found.total, found.expiring), (4, 1));
        assert_eq!(found.weeks[25].days, [1, 0, 1, 0, 0, 0, 0]);
        assert_eq!(found.weeks[24].days, [0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(found.since(), "5 January 2025");
        let mut hello = with(found);
        assert_eq!(
            hello.found.as_ref().map(|f| hello.lines(f)[2].clone()),
            Some("Claude Code may delete 1 within a week.".into())
        );
        hello.press(Key::Left);
        let lines = hello.found.as_ref().map(|f| hello.lines(f));
        assert_eq!(
            lines,
            Some([
                "Week of 14 December".into(),
                "1 session log".into(),
                "Codex CLI 1".into()
            ])
        );
        let words = hello.words();
        assert!(words.starts_with("📼 4 AI coding sessions"), "{words}");
        assert_eq!(words.matches('🟦').count(), 3, "{words}");
        assert!(words.ends_with("Powered by AgentOSS"), "{words}");
    }

    #[test]
    fn an_empty_computer_gets_an_empty_tape_and_no_zero_weeks() {
        let mut hello = with(Found::of(std::iter::empty(), day(2026, 12, 23)));
        hello.draw(9.1);
        assert!(hello.words().contains("ready to record"));
        assert_eq!(number(0), "0");
        assert_eq!(number(1_234_567), "1,234,567");
    }
}
