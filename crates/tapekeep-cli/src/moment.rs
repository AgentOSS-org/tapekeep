// why: the first seconds after an install look and behave alike in every AgentOSS product, so each of them carries this file byte for byte
#![allow(dead_code, reason = "every product draws with a part of the kit")]

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) type Rgb = [u8; 3];

pub(crate) const COLS: usize = 76;
pub(crate) const ROWS: usize = 21;
const FRAME: Duration = Duration::from_millis(40);
const FRAME_AT_REST: Duration = Duration::from_millis(80);
const LEAVE_AFTER: Duration = Duration::from_secs(90);
// why: the font of the picture holds ASCII and these, in this order
const LETTERS: &str = "·→←×✓─│●…▸↵–▲▼";

#[derive(Clone, Copy, PartialEq)]
enum Cell {
    Glyph(char, Rgb, Rgb, bool),
    Halves(Rgb, Rgb),
}

#[derive(Clone)]
pub(crate) struct Sheet {
    cells: Vec<Cell>,
}

// why: positions come from sine and cosine, and everything is cut to the card before it is used
#[expect(clippy::cast_possible_truncation, reason = "the value is clamped")]
pub(crate) fn whole(v: f32) -> i32 {
    v.round().clamp(-9_999.0, 9_999.0) as i32
}

#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(crate) fn mix(a: Rgb, b: Rgb, share: f32) -> Rgb {
    let s = share.clamp(0.0, 1.0);
    std::array::from_fn(|i| {
        (f32::from(a[i]) + (f32::from(b[i]) - f32::from(a[i])) * s).round() as u8
    })
}

// why: a movement that ends softly reads as finished, so nobody waits for more
pub(crate) fn ease(now: f32, begin: f32, long: f32) -> f32 {
    let t = ((now - begin) / long).clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

impl Sheet {
    pub fn new(paper: Rgb) -> Self {
        Self {
            cells: vec![Cell::Halves(paper, paper); COLS * ROWS],
        }
    }

    fn at(x: i32, row: i32) -> Option<usize> {
        let (x, row) = (usize::try_from(x).ok()?, usize::try_from(row).ok()?);
        (x < COLS && row < ROWS).then_some(row * COLS + x)
    }

    pub fn text(&mut self, x: i32, row: i32, text: &str, ink: Rgb) {
        self.write(x, row, text, ink, false);
    }

    pub fn bold(&mut self, x: i32, row: i32, text: &str, ink: Rgb) {
        self.write(x, row, text, ink, true);
    }

    pub fn right(&mut self, end: i32, row: i32, text: &str, ink: Rgb) {
        let long = i32::try_from(text.chars().count()).unwrap_or(0);
        self.write(end - long, row, text, ink, false);
    }

    fn write(&mut self, x: i32, row: i32, text: &str, ink: Rgb, is_bold: bool) {
        for (x, ch) in (x..).zip(text.chars()) {
            let Some(i) = Self::at(x, row) else { continue };
            let paper = match self.cells[i] {
                Cell::Glyph(_, _, paper, _) => paper,
                Cell::Halves(_, below) => below,
            };
            self.cells[i] = Cell::Glyph(printable(ch), ink, paper, is_bold);
        }
    }

    pub fn dot(&mut self, x: i32, y: i32, ink: Rgb, share: f32) {
        let Some(i) = Self::at(x, y.div_euclid(2)) else {
            return;
        };
        let (mut above, mut below) = match self.cells[i] {
            Cell::Halves(above, below) => (above, below),
            Cell::Glyph(_, _, paper, _) => (paper, paper),
        };
        if y.rem_euclid(2) == 0 {
            above = mix(above, ink, share);
        } else {
            below = mix(below, ink, share);
        }
        self.cells[i] = Cell::Halves(above, below);
    }

    // why: `far` is the distance from a shape in dots, so one line of math gives every shape smooth edges
    pub fn shape(
        &mut self,
        (left, top, right, bottom): (i32, i32, i32, i32),
        ink: Rgb,
        share: f32,
        far: impl Fn(f32, f32) -> f32,
    ) {
        for y in top..=bottom {
            for x in left..=right {
                #[expect(clippy::cast_precision_loss)]
                let cover = (0.5 - far(x as f32, y as f32)).clamp(0.0, 1.0);
                if cover > 0.0 {
                    self.dot(x, y, ink, cover * share);
                }
            }
        }
    }

    pub fn disc(&mut self, x: f32, y: f32, r: f32, ink: Rgb, share: f32) {
        let room = around(x, y, r + 1.0);
        self.shape(room, ink, share, |px, py| (px - x).hypot(py - y) - r);
    }

    pub fn ring(&mut self, x: f32, y: f32, r: f32, wide: f32, ink: Rgb) {
        let room = around(x, y, r + wide + 1.0);
        self.shape(room, ink, 1.0, |px, py| {
            ((px - x).hypot(py - y) - r).abs() - wide / 2.0
        });
    }

    pub fn line(&mut self, from: (f32, f32), to: (f32, f32), wide: f32, ink: Rgb, share: f32) {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let long = (dx * dx + dy * dy).max(0.001);
        let room = (
            whole(from.0.min(to.0) - wide - 1.0),
            whole(from.1.min(to.1) - wide - 1.0),
            whole(from.0.max(to.0) + wide + 1.0),
            whole(from.1.max(to.1) + wide + 1.0),
        );
        self.shape(room, ink, share, |x, y| {
            let t = (((x - from.0) * dx + (y - from.1) * dy) / long).clamp(0.0, 1.0);
            (x - from.0 - t * dx).hypot(y - from.1 - t * dy) - wide / 2.0
        });
    }

    pub fn block(&mut self, x: i32, y: i32, wide: i32, high: i32, ink: Rgb) {
        for y in y..y + high {
            for x in x..x + wide {
                self.dot(x, y, ink, 1.0);
            }
        }
    }

    // why: figures of seven dots stay readable in a small screenshot, where the text around them does not
    pub fn big(&mut self, x: i32, y: i32, text: &str, ink: Rgb) -> i32 {
        let mut at = x;
        for ch in text.chars() {
            let (wide, rows): (i32, [u8; 7]) = match ch {
                '0' => (5, [14, 17, 17, 17, 17, 17, 14]),
                '1' => (3, [2, 6, 2, 2, 2, 2, 7]),
                '2' => (5, [14, 17, 1, 6, 8, 16, 31]),
                '3' => (5, [30, 1, 1, 14, 1, 1, 30]),
                '4' => (5, [18, 18, 18, 31, 2, 2, 2]),
                '5' => (5, [31, 16, 30, 1, 1, 17, 14]),
                '6' => (5, [14, 16, 30, 17, 17, 17, 14]),
                '7' => (5, [31, 1, 2, 4, 4, 8, 8]),
                '8' => (5, [14, 17, 17, 14, 17, 17, 14]),
                '9' => (5, [14, 17, 17, 17, 15, 1, 14]),
                ',' => (2, [0, 0, 0, 0, 0, 1, 2]),
                '.' => (1, [0, 0, 0, 0, 0, 0, 1]),
                '×' => (5, [0, 17, 10, 4, 10, 17, 0]),
                _ => (2, [0; 7]),
            };
            for (y, row) in (y..).zip(rows) {
                for bit in 0..wide {
                    if row >> (wide - 1 - bit) & 1 == 1 {
                        self.dot(at + bit, y, ink, 1.0);
                    }
                }
            }
            at += wide + 1;
        }
        at
    }

    // why: one line and a high-contrast framed mark, bottom right, so the card stays about the product
    pub fn agentoss(&mut self, _ink: Rgb, quiet: Rgb, _paper: Rgb) {
        const BORDER: Rgb = [244, 246, 248];
        const FILL: Rgb = [14, 18, 22];
        const WIRE: Rgb = [176, 186, 196];
        const PIN: Rgb = [53, 199, 178];
        let (x, y) = (66, 31);
        self.block(x, y, 9, 9, BORDER);
        self.block(x + 1, y + 1, 7, 7, FILL);
        self.block(x + 2, y + 2, 1, 1, BORDER);
        self.block(x + 4, y + 2, 3, 1, WIRE);
        self.block(x + 2, y + 4, 3, 3, PIN);
        self.block(x + 6, y + 4, 1, 3, BORDER);
        self.right(65, 19, "Powered by AgentOSS", quiet);
    }

    fn ansi(&self, depth: Depth, before: Option<&Self>) -> String {
        let mut out = String::new();
        for row in 0..ROWS {
            let line = row * COLS..(row + 1) * COLS;
            let old = before.map(|b| &b.cells[line.clone()]);
            let mut next = usize::MAX;
            let (mut last_weight, mut last_ink, mut last_paper) = (None, None, None);
            for (x, cell) in self.cells[line].iter().enumerate() {
                if old.is_some_and(|old| old[x] == *cell) {
                    continue;
                }
                if next == usize::MAX {
                    let _ = write!(out, "\x1b[{}A", ROWS - row);
                }
                if next != x {
                    let _ = write!(out, "\x1b[{}G", x + 2);
                }
                next = x + 1;
                let (ch, ink, paper, is_bold) = match *cell {
                    Cell::Glyph(ch, ink, paper, is_bold) => (ch, ink, paper, is_bold),
                    Cell::Halves(above, below) if above == below => (' ', above, below, false),
                    Cell::Halves(above, below) => ('▀', above, below, false),
                };
                // why: over SSH the colours are most of the traffic, so only a new one is sent
                if ch != ' ' && last_weight != Some(is_bold) {
                    out.push_str(if is_bold { "\x1b[1m" } else { "\x1b[22m" });
                    last_weight = Some(is_bold);
                }
                if ch != ' ' && last_ink != Some(ink) {
                    let _ = write!(out, "\x1b[38;{}m", depth.colour(ink));
                    last_ink = Some(ink);
                }
                if last_paper != Some(paper) {
                    let _ = write!(out, "\x1b[48;{}m", depth.colour(paper));
                    last_paper = Some(paper);
                }
                out.push(ch);
            }
            if next != usize::MAX {
                let _ = write!(out, "\x1b[0m\r\x1b[{}B", ROWS - row);
            }
        }
        out
    }

    pub fn png(&self, font: &[u8]) -> io::Result<Vec<u8>> {
        const A_GLYPH: usize = 225;
        let font = miniz_oxide::inflate::decompress_to_vec_zlib(font)
            .map_err(|_| io::Error::other("the font of the card is broken"))?;
        let per_weight = 95 + LETTERS.chars().count();
        let place = |ch: char| match u32::from(ch) {
            code @ 32..=126 => usize::try_from(code - 32).unwrap_or(0),
            _ => LETTERS.chars().position(|l| l == ch).map_or(31, |i| 95 + i),
        };
        let paper = match self.cells[0] {
            Cell::Halves(paper, _) | Cell::Glyph(_, _, paper, _) => paper,
        };
        let mut raw = Vec::with_capacity(630 * 3_601);
        for y in 0..630 {
            raw.push(0);
            raw.extend(paper.repeat(30));
            for cell in &self.cells[y / 30 * COLS..(y / 30 + 1) * COLS] {
                match *cell {
                    Cell::Halves(above, below) => {
                        raw.extend(if y % 30 < 15 { above } else { below }.repeat(15));
                    }
                    Cell::Glyph(ch, ink, paper, is_bold) => {
                        let glyph = place(ch) + if is_bold { per_weight } else { 0 };
                        for x in 0..15 {
                            let dot = y % 30 * 15 + x;
                            let pair = font.get(glyph * A_GLYPH + dot / 2).copied().unwrap_or(0);
                            let share = if dot % 2 == 0 { pair >> 4 } else { pair & 15 };
                            raw.extend(mix(paper, ink, f32::from(share) / 15.0));
                        }
                    }
                }
            }
            raw.extend(paper.repeat(30));
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut part = |name: &[u8; 4], data: &[u8]| {
            let long = u32::try_from(data.len()).unwrap_or(0);
            png.extend(long.to_be_bytes());
            let begin = png.len();
            png.extend(name);
            png.extend(data);
            let sum = checksum(&png[begin..]);
            png.extend(sum.to_be_bytes());
        };
        part(b"IHDR", &[0, 0, 4, 176, 0, 0, 2, 118, 8, 2, 0, 0, 0]);
        part(
            b"IDAT",
            &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6),
        );
        part(b"IEND", &[]);
        Ok(png)
    }
}

// why: a name found on a computer can hold control codes or wide letters, and both would tear the card apart
fn printable(ch: char) -> char {
    match ch {
        ' '..='~' | '\u{a1}'..='\u{ac}' | '\u{ae}'..='\u{24f}' => ch,
        _ if LETTERS.contains(ch) => ch,
        _ => '?',
    }
}

fn around(x: f32, y: f32, r: f32) -> (i32, i32, i32, i32) {
    (whole(x - r), whole(y - r), whole(x + r), whole(y + r))
}

fn checksum(data: &[u8]) -> u32 {
    !data.iter().fold(u32::MAX, |sum, byte| {
        (0..8).fold(sum ^ u32::from(*byte), |sum, _| {
            sum >> 1 ^ (0xEDB8_8320 * (sum & 1))
        })
    })
}

fn base64(data: &[u8]) -> String {
    const SIGNS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for three in data.chunks(3) {
        let bits = (0..3).fold(0_usize, |bits, i| {
            bits << 8 | usize::from(three.get(i).copied().unwrap_or(0))
        });
        for i in 0..4 {
            out.push(if i <= three.len() {
                char::from(SIGNS[bits >> (18 - 6 * i) & 63])
            } else {
                '='
            });
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Depth {
    Full,
    Indexed,
}

impl Depth {
    fn colour(self, [r, g, b]: Rgb) -> String {
        if self == Self::Full {
            return format!("2;{r};{g};{b}");
        }
        let near = |v: u8| match v {
            0..=47 => 0_u8,
            48..=114 => 1,
            _ => (v - 35) / 40,
        };
        let step = |i: u8| if i == 0 { 0 } else { 55 + 40 * i };
        let grey = u8::try_from((u16::from(r) + u16::from(g) + u16::from(b)) / 3).unwrap_or(0);
        let shade = grey.saturating_sub(3) / 10;
        let far = |[x, y, z]: Rgb| {
            u32::from(x.abs_diff(r)).pow(2)
                + u32::from(y.abs_diff(g)).pow(2)
                + u32::from(z.abs_diff(b)).pow(2)
        };
        let (x, y, z) = (near(r), near(g), near(b));
        let is_grey = shade < 24 && far([8 + 10 * shade; 3]) < far([step(x), step(y), step(z)]);
        format!(
            "5;{}",
            if is_grey {
                232 + shade
            } else {
                16 + 36 * x + 6 * y + z
            }
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Char(char),
    Left,
    Right,
    Enter,
    Back,
    Stop,
}

pub(crate) enum Next {
    Stay,
    // why: the installer reads this number to know whether to start the product
    Leave(u8),
}

pub(crate) trait Scene {
    fn draw(&mut self, seconds: f32) -> Sheet;
    fn press(&mut self, key: Key) -> Next;
    fn is_typing(&self) -> bool {
        false
    }
    // why: a key that skips the show must land on the finished card
    fn finish(&mut self);
    fn is_finished(&self) -> bool;
    fn note(&mut self, text: String);
    fn words(&self) -> String;
    // why: somebody who sees the picture has no keys to press, so the address stands in their place
    fn picture(&mut self) -> Sheet;
}

pub(crate) struct Kit {
    pub product: &'static str,
    pub font: &'static [u8],
}

pub(crate) fn can_play() -> bool {
    depth_here().is_some() && window().is_some_and(|(cols, rows)| cols > COLS + 1 && rows > ROWS)
}

fn depth_here() -> Option<Depth> {
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let is_terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    if !is_terminal || set("NO_COLOR").is_some() || set("CI").is_some() {
        return None;
    }
    if cfg!(windows) {
        return set("WT_SESSION").map(|_| Depth::Full);
    }
    let term = set("TERM")?;
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"].into_iter().find_map(set);
    let has_symbols = locale.map_or(cfg!(target_os = "macos"), |l| {
        let l = l.to_ascii_lowercase();
        l.contains("utf-8") || l.contains("utf8")
    });
    if !has_symbols || term == "dumb" || term == "linux" {
        return None;
    }
    let is_full = set("COLORTERM").is_some_and(|c| c == "truecolor" || c == "24bit");
    Some(if is_full { Depth::Full } else { Depth::Indexed })
}

// why: every way out, an error too, gives the person their cursor and their letters back
struct Curtain;

impl Drop for Curtain {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[0m\x1b[?7h\x1b[?25h");
        let _ = out.flush();
    }
}

impl Kit {
    pub fn play(&self, scene: &mut dyn Scene) -> io::Result<u8> {
        let Some(depth) = depth_here().filter(|_| can_play()) else {
            println!("{}", scene.words());
            return Ok(0);
        };
        let mut keys = Keys::open()?;
        let _curtain = Curtain;
        let size = window();
        let mut out = io::stdout();
        out.write_all(format!("\x1b[?25l\x1b[?7l{}", "\r\n".repeat(ROWS + 1)).as_bytes())?;
        let mut before: Option<Sheet> = None;
        let mut has_copied = false;
        let began = Instant::now();
        let mut last_key = began;
        let code = loop {
            let frame = Instant::now();
            let sheet = scene.draw(began.elapsed().as_secs_f32());
            let change = sheet.ansi(depth, before.as_ref());
            if !change.is_empty() {
                out.write_all(format!("\x1b[?2026h{change}\x1b[?2026l").as_bytes())?;
                out.flush()?;
            }
            before = Some(sheet);
            if window() != size {
                break 0;
            }
            let is_resting = scene.is_finished() && last_key.elapsed() > Duration::from_secs(4);
            let long = if is_resting { FRAME_AT_REST } else { FRAME };
            if let Some(key) = keys.next(long.saturating_sub(frame.elapsed())) {
                last_key = Instant::now();
                // why: a key ends the show early, and a key that the card names does its work at once
                if key != Key::Stop && !scene.is_typing() && !scene.is_finished() {
                    scene.finish();
                    if !matches!(key, Key::Char('s' | 'c')) {
                        continue;
                    }
                    scene.draw(began.elapsed().as_secs_f32());
                }
                match key {
                    Key::Stop => break 130,
                    Key::Char('s') if !scene.is_typing() => {
                        let said = match self.save(&scene.picture()) {
                            Ok(path) => format!("Saved {}", in_home(&path)),
                            Err(e) => format!("Could not save it: {e}"),
                        };
                        scene.note(said);
                    }
                    Key::Char('c') if !scene.is_typing() => {
                        let words = base64(scene.words().as_bytes());
                        out.write_all(format!("\x1b]52;c;{words}\x07").as_bytes())?;
                        has_copied = true;
                        scene.note("Copied. Text also stays below this card.".into());
                    }
                    _ => {
                        if let Next::Leave(code) = scene.press(key) {
                            break code;
                        }
                    }
                }
            } else if last_key.elapsed() > LEAVE_AFTER {
                break 0;
            }
        };
        out.write_all(b"\r\n")?;
        if has_copied {
            println!("{}\r\n", scene.words().replace('\n', "\r\n"));
        }
        Ok(code)
    }

    fn save(&self, sheet: &Sheet) -> io::Result<PathBuf> {
        let home = std::env::home_dir().ok_or_else(|| io::Error::other("no home folder"))?;
        let folder = ["Pictures", "Downloads"]
            .into_iter()
            .map(|name| home.join(name))
            .find(|folder| folder.is_dir())
            .unwrap_or(home);
        let png = sheet.png(self.font)?;
        for n in 1..1_000 {
            let name = match n {
                1 => format!("{}-card.png", self.product),
                n => format!("{}-card-{n}.png", self.product),
            };
            let path = folder.join(name);
            match std::fs::File::create_new(&path) {
                Ok(mut file) => return file.write_all(&png).map(|()| path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("there are too many cards already"))
    }

    pub fn save_as(&self, scene: &mut dyn Scene, path: &Path) -> io::Result<()> {
        scene.finish();
        scene.draw(f32::from(u16::MAX));
        std::fs::write(path, scene.picture().png(self.font)?)
    }
}

pub(crate) fn in_home(path: &Path) -> String {
    match std::env::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf))
    {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

// why: a started tenth counts, so the card never claims to be faster than it was
fn tenths_since(start: u64) -> Option<u64> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let took = now.as_millis().checked_sub(u128::from(start))?;
    u64::try_from(took.div_ceil(100))
        .ok()
        .filter(|tenths| *tenths < 36_000)
}

pub(crate) fn installed_in(start: Option<u64>) -> String {
    match start.and_then(tenths_since) {
        Some(tenths) => format!("installed in {}.{} seconds", tenths / 10, tenths % 10),
        None => String::new(),
    }
}

#[cfg(unix)]
fn window() -> Option<(usize, usize)> {
    let size = rustix::termios::tcgetwinsize(io::stdout()).ok()?;
    (size.ws_col > 0).then(|| (usize::from(size.ws_col), usize::from(size.ws_row)))
}

#[cfg(windows)]
fn window() -> Option<(usize, usize)> {
    Some((COLS + 4, ROWS + 4))
}

#[cfg(unix)]
struct Keys {
    before: rustix::termios::Termios,
    typed: Vec<u8>,
}

#[cfg(unix)]
impl Drop for Keys {
    fn drop(&mut self) {
        use rustix::termios::{OptionalActions, tcsetattr};
        let _ = tcsetattr(io::stdin(), OptionalActions::Flush, &self.before);
    }
}

#[cfg(unix)]
impl Keys {
    fn open() -> io::Result<Self> {
        use rustix::termios::{
            LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr,
        };
        let before = tcgetattr(io::stdin())?;
        let mut now = before.clone();
        now.local_modes
            .remove(LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG | LocalModes::IEXTEN);
        now.special_codes[SpecialCodeIndex::VMIN] = 0;
        now.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(io::stdin(), OptionalActions::Now, &now)?;
        Ok(Self {
            before,
            typed: Vec::new(),
        })
    }

    fn next(&mut self, wait: Duration) -> Option<Key> {
        let mut bytes = [0; 64];
        if let Ok(n) = rustix::io::read(io::stdin(), &mut bytes) {
            self.typed.extend(&bytes[..n]);
        }
        while !self.typed.is_empty() {
            let (key, used) = key_of(&self.typed);
            self.typed.drain(..used);
            if key.is_some() {
                return key;
            }
        }
        std::thread::sleep(wait);
        None
    }
}

#[cfg(windows)]
struct Keys(std::sync::mpsc::Receiver<Key>);

// why: reading single keys on Windows needs unsafe calls, so there a letter counts after Enter
#[cfg(windows)]
impl Keys {
    fn open() -> io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            while io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
                let typed = line.trim();
                let keys = typed.chars().map(Key::Char);
                let end = (typed.chars().count() != 1).then_some(Key::Enter);
                for key in keys.chain(end) {
                    if tx.send(key).is_err() {
                        return;
                    }
                }
                line.clear();
            }
        });
        Ok(Self(rx))
    }

    fn next(&mut self, wait: Duration) -> Option<Key> {
        self.0.recv_timeout(wait).ok()
    }
}

#[cfg(any(unix, test))]
fn key_of(bytes: &[u8]) -> (Option<Key>, usize) {
    match bytes {
        [0x1b, b'[' | b'O', rest @ ..] => {
            let end = rest.iter().position(|b| matches!(b, 0x40..=0x7e));
            let key = match end.map(|end| rest[end]) {
                Some(b'C') => Some(Key::Right),
                Some(b'D') => Some(Key::Left),
                _ => None,
            };
            (key, end.map_or(bytes.len(), |end| end + 3))
        }
        [3 | 4, ..] => (Some(Key::Stop), 1),
        [b'\r' | b'\n', ..] => (Some(Key::Enter), 1),
        [8 | 0x7f, ..] => (Some(Key::Back), 1),
        [byte @ 0x20..=0x7e, ..] => (Some(Key::Char(char::from(*byte))), 1),
        _ => (None, 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_text_and_checksums_are_right() {
        for (bytes, key, used) in [
            (&b"\x1b[C"[..], Some(Key::Right), 3),
            (b"\x1bODs", Some(Key::Left), 3),
            (b"\x1b[1;5Cs", Some(Key::Right), 6),
            (b"\x1b[3~s", None, 4),
            (b"\x1b[", None, 2),
            (b"\x1b", None, 1),
            (b"\x03", Some(Key::Stop), 1),
            (b"Nova\r", Some(Key::Char('N')), 1),
            (b"\xc3\xb6", None, 1),
        ] {
            assert_eq!(key_of(bytes), (key, used), "{bytes:?}");
        }
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"AgentOSS"), "QWdlbnRPU1M=");
        assert_eq!(checksum(b"IEND"), 0xAE42_6082);
    }

    #[test]
    fn colours_find_their_nearest_number() {
        assert_eq!(Depth::Indexed.colour([255, 255, 255]), "5;231");
        assert_eq!(Depth::Indexed.colour([0, 0, 0]), "5;16");
        assert_eq!(Depth::Indexed.colour([232, 84, 34]), "5;166");
        assert_eq!(Depth::Full.colour([1, 2, 3]), "2;1;2;3");
    }

    #[test]
    fn only_what_changed_is_sent() {
        let before = Sheet::new([0; 3]);
        assert_eq!(before.ansi(Depth::Full, Some(&before)), "");
        let mut now = before.clone();
        now.text(3, 2, "ab", [9; 3]);
        let sent = now.ansi(Depth::Full, Some(&before));
        assert_eq!(
            sent,
            "\x1b[19A\x1b[5G\x1b[22m\x1b[38;2;9;9;9m\x1b[48;2;0;0;0mab\x1b[0m\r\x1b[19B"
        );
        let mut named = before.clone();
        named.text(3, 2, "a\n\x1b]0;b\u{7}é漢↵", [9; 3]);
        let sent = named.ansi(Depth::Full, Some(&before));
        assert!(sent.contains("ma??]0;b?é?↵\x1b[0m"), "{sent:?}");
        now.text(75, 0, "xyz", [1; 3]);
        now.dot(-1, -1, [1; 3], 1.0);
    }
}
