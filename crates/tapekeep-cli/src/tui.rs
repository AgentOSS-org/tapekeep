//! One 16-row frame on the alternate screen, drawn from row 1 on every key and every resize.
//!
//! Layout: header, hairline, 12 body rows, hairline, footer. Every row is clipped to the window's
//! display width and positioned with explicit row moves so the terminal never wraps or scrolls.

use std::{
    future::Future,
    io::{self, IsTerminal, Write as _},
    time::Duration,
};

use tokio::sync::mpsc::UnboundedReceiver;
use unicode_normalization::char::is_combining_mark;

pub(crate) const ROWS: usize = 16;
pub(crate) const BODY: usize = ROWS - 4;
const MIN_COLS: usize = 60;
const MAX_COLS: usize = 88;
const TICK: Duration = Duration::from_millis(100);
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Whether an interactive alternate-screen TUI can be drawn and answered in this terminal.
pub(crate) fn has_screen() -> bool {
    if !cfg!(unix) {
        return false;
    }
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() || set("CI").is_some() {
        return false;
    }
    let Some(term) = set("TERM") else {
        return false;
    };
    if term == "dumb" || term == "linux" {
        return false;
    }
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"].into_iter().find_map(set);
    locale.map_or(cfg!(target_os = "macos"), |l| {
        let lower = l.to_ascii_lowercase();
        lower.contains("utf-8") || lower.contains("utf8")
    })
}

pub(crate) fn has_colour() -> bool {
    io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        && std::env::var("TERM").is_ok_and(|t| !t.is_empty() && t != "dumb")
}

pub(crate) fn paint_inline(code: &str, text: &str) -> String {
    if has_colour() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

pub(crate) fn inline_bold(text: &str) -> String {
    paint_inline("1", text)
}

pub(crate) fn inline_quiet(text: &str) -> String {
    paint_inline("2", text)
}

pub(crate) fn inline_good() -> String {
    paint_inline("32", "✓")
}

pub(crate) fn inline_warn() -> String {
    paint_inline("33", "!")
}

// Text & display width --------------------------------------------------------

/// Terminal column width of a single Unicode scalar (0 for controls/combining marks, 2 for wide
/// East Asian / fullwidth / emoji code points, 1 otherwise).
pub(crate) fn char_width(c: char) -> usize {
    if c.is_control() || is_combining_mark(c) || matches!(c, '\u{200B}'..='\u{200F}' | '\u{FEFF}') {
        return 0;
    }
    if is_wide_char(c) { 2 } else { 1 }
}

fn is_wide_char(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    )
}

pub(crate) fn width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// Cuts `text` to at most `cols` columns, appending `…` when truncated.
pub(crate) fn clip(text: &str, cols: usize) -> String {
    if width(text) <= cols {
        return text.to_string();
    }
    if cols == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut kept: String = text
        .chars()
        .take_while(|c| {
            used += char_width(*c);
            used < cols
        })
        .collect();
    kept.push('…');
    kept
}

pub(crate) fn pad(text: &str, cols: usize) -> String {
    let text = clip(text, cols);
    let gap = cols.saturating_sub(width(&text));
    text + &" ".repeat(gap)
}

/// Wraps `text` at spaces into at most `rows` lines of at most `cols` display columns.
pub(crate) fn wrap(text: &str, cols: usize, rows: usize) -> Vec<String> {
    if cols == 0 || rows == 0 {
        return Vec::new();
    }
    let mut done: Vec<String> = Vec::new();
    let mut row = String::new();
    for word in text.split_whitespace() {
        let mut word = word.to_string();
        if !row.is_empty() && width(&row) + 1 + width(&word) > cols {
            done.push(std::mem::take(&mut row));
        }
        while width(&word) > cols {
            let mut used = 0;
            let head: String = word
                .chars()
                .take_while(|c| {
                    used += char_width(*c);
                    used <= cols
                })
                .collect();
            if head.is_empty() {
                break;
            }
            word = word[head.len()..].to_string();
            done.push(head);
        }
        if !row.is_empty() {
            row.push(' ');
        }
        row += &word;
    }
    if !row.is_empty() {
        done.push(row);
    }
    if done.len() > rows {
        let rest = done.split_off(rows.saturating_sub(1)).join(" ");
        done.push(clip(&rest, cols));
    }
    done
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ink {
    Plain,
    Bold,
    Dim,
    Accent,
    Good,
    Warn,
    Bad,
}

impl Ink {
    fn code(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Bold => "1",
            Self::Dim => "2",
            Self::Accent => "1;38;5;69",
            Self::Good => "32",
            Self::Warn => "33",
            Self::Bad => "31",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Line(Vec<(Ink, String)>);

impl Line {
    pub fn new() -> Self {
        Self::default()
    }

    /// Strips control characters so paths, session titles, or server errors can never hijack the terminal.
    pub fn add(mut self, ink: Ink, text: impl AsRef<str>) -> Self {
        self.0.push((
            ink,
            text.as_ref().chars().filter(|c| !c.is_control()).collect(),
        ));
        self
    }

    pub fn plain(self, text: impl AsRef<str>) -> Self {
        self.add(Ink::Plain, text)
    }

    pub fn bold(self, text: impl AsRef<str>) -> Self {
        self.add(Ink::Bold, text)
    }

    pub fn dim(self, text: impl AsRef<str>) -> Self {
        self.add(Ink::Dim, text)
    }

    pub fn accent(self, text: impl AsRef<str>) -> Self {
        self.add(Ink::Accent, text)
    }

    pub fn width(&self) -> usize {
        self.0.iter().map(|(_, text)| width(text)).sum()
    }

    #[cfg(test)]
    pub fn text(&self) -> String {
        self.0.iter().map(|(_, text)| text.as_str()).collect()
    }

    fn clip(self, cols: usize) -> Self {
        if self.width() <= cols {
            return self;
        }
        let mut left = cols;
        let mut kept = Vec::new();
        for (ink, text) in self.0 {
            if width(&text) >= left {
                kept.push((ink, clip(&(text + "  "), left)));
                break;
            }
            left -= width(&text);
            kept.push((ink, text));
        }
        Self(kept)
    }

    fn paint(&self, has_colour: bool) -> String {
        let paint = |(ink, text): &(Ink, String)| match ink.code() {
            code if has_colour && !code.is_empty() => format!("\x1b[{code}m{text}\x1b[0m"),
            _ => text.clone(),
        };
        self.0.iter().map(paint).collect()
    }
}

/// Selection prefix for interactive menu rows.
pub(crate) fn mark(is_selected: bool) -> Line {
    Line::new().accent(if is_selected { "  ▸ " } else { "    " })
}

// Frame -----------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub(crate) struct Frame {
    pub badge: &'static str,
    pub place: &'static str,
    pub body: Vec<Line>,
    pub footer: &'static str,
    /// Optional `(body_row, col)` cursor position for text input screens.
    pub cursor: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Size {
    pub cols: usize,
    pub rows: usize,
}

impl Size {
    fn is_enough(self) -> bool {
        self.cols >= MIN_COLS && self.rows >= ROWS
    }

    /// Usable columns between the 2-column left and right margins.
    pub fn inner(self) -> usize {
        self.cols.min(MAX_COLS).saturating_sub(4)
    }
}

impl Frame {
    /// Produces the exact rows of the frame from top to bottom, none wider than the terminal.
    pub fn rows(&self, size: Size) -> Vec<Line> {
        if !size.is_enough() {
            let now = format!("This window is {}×{}.", size.cols, size.rows);
            let need = format!("Tapekeep needs {MIN_COLS}×{ROWS}. Make it larger.");
            let rows = [
                Line::new().accent("◉ tapekeep"),
                Line::new().plain(now),
                Line::new().plain(need),
                Line::new().dim("Ctrl+C quit"),
            ];
            return rows
                .into_iter()
                .take(size.rows)
                .map(|row| row.clip(size.cols))
                .collect();
        }
        debug_assert!(
            self.body.len() <= BODY,
            "{} rows exceed BODY={BODY}: {:?}",
            self.body.len(),
            self.body
        );
        let cols = size.cols.min(MAX_COLS);
        let edge = || Line::new().dim("─".repeat(cols));
        let head = Line::new()
            .accent("  ◉ tapekeep")
            .dim(concat!(" ", env!("CARGO_PKG_VERSION")));
        let badge = match self.badge {
            "" => head.clone(),
            badge => head.clone().add(Ink::Good, "   ✓ ").dim(badge),
        };
        let head = if badge.width() + width(self.place) + 4 <= cols {
            badge
        } else {
            head
        };
        let gap = cols.saturating_sub(head.width() + width(self.place) + 2);
        let mut rows = vec![head.plain(" ".repeat(gap)).dim(self.place), edge()];
        rows.extend(self.body.iter().take(BODY).cloned());
        rows.resize(ROWS - 2, Line::new());
        rows.extend([edge(), Line::new().dim(format!("  {}", self.footer))]);
        rows.into_iter().map(|row| row.clip(cols)).collect()
    }

    /// Emits a single flicker-free synchronized update for the whole frame (no newlines).
    fn paint(&self, size: Size, has_colour: bool) -> String {
        let mut out = String::from("\x1b[?2026h\x1b[?25l\x1b[H\x1b[2J");
        for (n, row) in (1..).zip(self.rows(size)) {
            out += &format!("\x1b[{n};1H{}", row.paint(has_colour));
        }
        if let Some((row, col)) = self.cursor.filter(|_| size.is_enough()) {
            out += &format!("\x1b[{};{}H\x1b[?25h", row + 3, col.min(size.cols - 1) + 1);
        }
        out + "\x1b[?2026l"
    }
}

// Keys ------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Key {
    Char(char),
    Enter,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Backspace,
    Delete,
    ClearLine,
    /// Ctrl+C, Ctrl+D, or a closed terminal.
    Quit,
}

#[cfg(any(unix, test))]
#[derive(Default)]
struct Keys {
    waiting: Vec<u8>,
}

#[cfg(any(unix, test))]
impl Keys {
    fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.waiting.extend(bytes);
        let mut keys = Vec::new();
        while let Some((used, key)) = Self::first(&self.waiting) {
            self.waiting.drain(..used);
            keys.extend(key);
        }
        keys
    }

    /// Flush a lone trailing Esc byte once the read timeout passes with no follow-up byte.
    fn rest(&mut self) -> Option<Key> {
        let is_esc = self.waiting.first() == Some(&0x1b);
        self.waiting.clear();
        is_esc.then_some(Key::Esc)
    }

    fn first(bytes: &[u8]) -> Option<(usize, Option<Key>)> {
        let first = *bytes.first()?;
        let one = |key| Some((1, Some(key)));
        match first {
            3 | 4 => one(Key::Quit),
            b'\r' | b'\n' => one(Key::Enter),
            127 | 8 => one(Key::Backspace),
            21 => one(Key::ClearLine),
            1 => one(Key::Home),
            5 => one(Key::End),
            0x1b => match *bytes.get(1)? {
                b'[' | b'O' => {
                    let end = 2 + bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b))?;
                    let key = match (&bytes[2..end], bytes[end]) {
                        (_, b'A') => Some(Key::Up),
                        (_, b'B') => Some(Key::Down),
                        (_, b'C') => Some(Key::Right),
                        (_, b'D') => Some(Key::Left),
                        (_, b'H') | (b"1" | b"7", b'~') => Some(Key::Home),
                        (_, b'F') | (b"4" | b"8", b'~') => Some(Key::End),
                        (b"3", b'~') => Some(Key::Delete),
                        _ => None,
                    };
                    Some((end + 1, key))
                }
                0x1b => one(Key::Esc),
                _ => Some((2, None)),
            },
            0..0x20 => Some((1, None)),
            _ => {
                let long = match first {
                    0..0x80 => 1,
                    0xc0..0xe0 => 2,
                    0xe0..0xf0 => 3,
                    0xf0..0xf8 => 4,
                    _ => return Some((1, None)),
                };
                let raw = bytes.get(..long)?;
                match std::str::from_utf8(raw).ok().and_then(|s| s.chars().next()) {
                    Some(c) if !c.is_control() => Some((long, Some(Key::Char(c)))),
                    Some(_) => Some((long, None)),
                    None => Some((1, None)),
                }
            }
        }
    }
}

// Text editor -----------------------------------------------------------------

/// Single-line text editor with Unicode cursor navigation and optional masking.
#[derive(Debug, Clone, Default)]
pub(crate) struct Editor {
    text: Vec<char>,
    at: usize,
}

impl Editor {
    pub fn new(text: &str) -> Self {
        let text: Vec<char> = text.chars().filter(|c| !c.is_control()).collect();
        Self {
            at: text.len(),
            text,
        }
    }

    pub fn value(&self) -> String {
        self.text.iter().collect()
    }

    pub fn press(&mut self, key: Key) -> bool {
        match key {
            Key::Char(c) => {
                self.text.insert(self.at, c);
                self.at += 1;
            }
            Key::Left => self.at = self.at.saturating_sub(1),
            Key::Right => self.at = (self.at + 1).min(self.text.len()),
            Key::Home => self.at = 0,
            Key::End => self.at = self.text.len(),
            Key::Backspace if self.at > 0 => {
                self.at -= 1;
                self.text.remove(self.at);
            }
            Key::Delete if self.at < self.text.len() => {
                self.text.remove(self.at);
            }
            Key::Backspace | Key::Delete => {}
            Key::ClearLine => *self = Self::default(),
            _ => return false,
        }
        true
    }

    /// Returns `(visible_slice, cursor_column)` fitted to `cols` columns with sideways scroll.
    pub fn view(
        &self,
        cols: usize,
        secret_range: impl Fn(&[char]) -> std::ops::Range<usize>,
    ) -> (String, usize) {
        let secret = secret_range(&self.text);
        let shown: Vec<char> = self
            .text
            .iter()
            .enumerate()
            .map(|(n, c)| if secret.contains(&n) { '•' } else { *c })
            .collect();
        let wide = |chars: &[char]| chars.iter().map(|c| char_width(*c)).sum::<usize>();
        let mut from = 0;
        while wide(&shown[from..self.at]) >= cols && from < self.at {
            from += 1;
        }
        let mut used = 0;
        let visible = shown[from..].iter().take_while(|c| {
            used += char_width(**c);
            used <= cols
        });
        (visible.collect(), wide(&shown[from..self.at]))
    }
}

/// Mask every character of a password or bearer token while it is typed.
pub(crate) fn mask_all(chars: &[char]) -> std::ops::Range<usize> {
    0..chars.len()
}

/// Leave ordinary non-secret input visible.
pub(crate) fn mask_none(_: &[char]) -> std::ops::Range<usize> {
    0..0
}

// Screen ----------------------------------------------------------------------

pub(crate) enum Waited<T> {
    Done(T),
    Back,
    Quit,
}

/// Alternate-screen RAII guard. Dropping it always restores the terminal, even after a panic.
pub(crate) struct Screen {
    keys: UnboundedReceiver<Key>,
    has_colour: bool,
    _terminal: sys::Terminal,
}

impl Screen {
    pub fn enter() -> io::Result<Self> {
        let (send, keys) = tokio::sync::mpsc::unbounded_channel();
        Ok(Self {
            _terminal: sys::Terminal::enter(send)?,
            keys,
            has_colour: has_colour(),
        })
    }

    pub fn size(&self) -> Size {
        sys::size()
    }

    fn draw(&self, frame: &Frame, size: Size) {
        let mut out = io::stdout().lock();
        let _ = out
            .write_all(frame.paint(size, self.has_colour).as_bytes())
            .and_then(|()| out.flush());
    }

    /// Displays `view` until a key arrives, redrawing automatically on terminal resize.
    pub async fn key(&mut self, view: impl Fn(Size) -> Frame) -> Key {
        let mut size = self.size();
        self.draw(&view(size), size);
        loop {
            match tokio::time::timeout(TICK, self.keys.recv()).await {
                Ok(key) => return key.unwrap_or(Key::Quit),
                Err(_) if self.size() != size => {
                    size = self.size();
                    self.draw(&view(size), size);
                }
                Err(_) => {}
            }
        }
    }

    /// Animates a spinner frame while `work` runs, letting Esc go back or Ctrl+C quit.
    pub async fn wait<T>(
        &mut self,
        view: impl Fn(Size, char) -> Frame,
        work: impl Future<Output = T>,
    ) -> Waited<T> {
        let mut every = tokio::time::interval(TICK);
        let mut signs = SPINNER.into_iter().cycle();
        tokio::pin!(work);
        loop {
            tokio::select! {
                done = &mut work => return Waited::Done(done),
                key = self.keys.recv() => match key {
                    Some(Key::Quit) | None => return Waited::Quit,
                    Some(Key::Esc) => return Waited::Back,
                    Some(_) => {}
                },
                _ = every.tick() => {
                    let size = self.size();
                    self.draw(&view(size, signs.next().unwrap_or('·')), size);
                }
            }
        }
    }
}

#[cfg(unix)]
mod sys {
    use std::{
        io::{self, Write as _},
        sync::{
            Arc, Mutex, Once, PoisonError,
            atomic::{AtomicBool, Ordering},
        },
        thread::JoinHandle,
        time::{Duration, Instant},
    };

    use rustix::termios::{
        InputModes, LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr,
        tcgetwinsize, tcsetattr,
    };
    use tokio::{
        signal::unix::{SignalKind, signal},
        sync::mpsc::UnboundedSender,
    };

    use super::{Key, Keys, Size};

    static BEFORE: Mutex<Option<Termios>> = Mutex::new(None);
    static HOOKS: Once = Once::new();

    fn restore() {
        let Some(before) = BEFORE.lock().unwrap_or_else(PoisonError::into_inner).take() else {
            return;
        };
        let mut out = io::stdout();
        let _ = out
            .write_all(b"\x1b[?2026l\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l")
            .and_then(|()| out.flush());
        let _ = tcsetattr(io::stdin(), OptionalActions::Flush, &before);
    }

    fn hook() {
        let then = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            then(info);
        }));
        for (kind, code) in [(SignalKind::terminate(), 143), (SignalKind::hangup(), 129)] {
            if let Ok(mut sig) = signal(kind) {
                tokio::spawn(async move {
                    sig.recv().await;
                    restore();
                    #[expect(
                        clippy::exit,
                        reason = "terminate cleanly after restoring terminal state on SIGTERM/SIGHUP"
                    )]
                    std::process::exit(code);
                });
            }
        }
    }

    pub(super) fn size() -> Size {
        match tcgetwinsize(io::stdout()) {
            Ok(s) if s.ws_col > 0 && s.ws_row > 0 => Size {
                cols: s.ws_col.into(),
                rows: s.ws_row.into(),
            },
            _ => Size { cols: 80, rows: 24 },
        }
    }

    pub(super) struct Terminal {
        is_over: Arc<AtomicBool>,
        reader: Option<JoinHandle<()>>,
    }

    impl Terminal {
        pub(super) fn enter(send: UnboundedSender<Key>) -> io::Result<Self> {
            let stdin = io::stdin();
            let before = tcgetattr(&stdin)?;
            let mut raw = before.clone();
            raw.local_modes.remove(
                LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG | LocalModes::IEXTEN,
            );
            raw.input_modes.remove(InputModes::IXON);
            // why: a 100 ms read timeout lets macOS `/dev/tty` exit cleanly and disambiguates lone Esc
            raw.special_codes[SpecialCodeIndex::VMIN] = 0;
            raw.special_codes[SpecialCodeIndex::VTIME] = 1;
            HOOKS.call_once(hook);
            *BEFORE.lock().unwrap_or_else(PoisonError::into_inner) = Some(before);
            let is_over = Arc::new(AtomicBool::new(false));
            let mut this = Self {
                is_over: Arc::clone(&is_over),
                reader: None,
            };
            tcsetattr(&stdin, OptionalActions::Now, &raw)?;
            let mut out = io::stdout();
            out.write_all(b"\x1b[?1049h\x1b[?7l\x1b[?25l")?;
            out.flush()?;
            this.reader = Some(std::thread::spawn(move || read(&is_over, &send)));
            Ok(this)
        }
    }

    impl Drop for Terminal {
        fn drop(&mut self) {
            self.is_over.store(true, Ordering::Relaxed);
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
            restore();
        }
    }

    fn read(is_over: &AtomicBool, send: &UnboundedSender<Key>) {
        let mut keys = Keys::default();
        let mut bytes = [0; 256];
        let mut empty = 0;
        let stdin = io::stdin();
        while !is_over.load(Ordering::Relaxed) {
            let began = Instant::now();
            let found = match rustix::io::read(&stdin, &mut bytes) {
                Ok(0) => {
                    empty = if began.elapsed() < Duration::from_millis(20) {
                        empty + 1
                    } else {
                        0
                    };
                    if empty > 20 {
                        return;
                    }
                    keys.rest().into_iter().collect()
                }
                Ok(n) => {
                    empty = 0;
                    keys.feed(&bytes[..n])
                }
                Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => continue,
                Err(_) => return,
            };
            for key in found {
                if send.send(key).is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(not(unix))]
mod sys {
    use std::io;

    use super::{Key, Size};

    pub(super) struct Terminal;

    impl Terminal {
        pub(super) fn enter(_: tokio::sync::mpsc::UnboundedSender<Key>) -> io::Result<Self> {
            Err(io::Error::other(
                "interactive alternate-screen setup needs Linux or macOS",
            ))
        }
    }

    pub(super) fn size() -> Size {
        Size { cols: 80, rows: 24 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(editor: &mut Editor, keys: &[Key]) {
        for key in keys {
            assert!(editor.press(*key));
        }
    }

    #[test]
    fn editor_handles_wide_chars_scrolling_and_secret_masking() {
        let mut editor = Editor::new("a李b");
        assert_eq!(editor.view(20, mask_none), ("a李b".into(), 4));
        typed(&mut editor, &[Key::Left]);
        assert_eq!(editor.view(20, mask_none).1, 3);
        typed(&mut editor, &[Key::Backspace]);
        assert_eq!(editor.view(20, mask_none), ("ab".into(), 1));
        typed(
            &mut editor,
            &[
                Key::Char('é'),
                Key::Char('李'),
                Key::Home,
                Key::Delete,
                Key::End,
                Key::Char('Z'),
            ],
        );
        assert_eq!(
            (editor.value().as_str(), editor.view(20, mask_none).1),
            ("é李bZ", 5)
        );

        let mut secret = Editor::default();
        for c in "hunter2secret".chars() {
            secret.press(Key::Char(c));
            let (shown, _) = secret.view(40, mask_all);
            assert!(!shown.contains('h') && !shown.contains('2'), "{shown}");
        }
        assert_eq!(secret.view(40, mask_all).0, "•••••••••••••");
        assert_eq!(secret.value(), "hunter2secret");

        let mut long = Editor::new(&"李".repeat(60));
        for _ in 0..61 {
            let (shown, cursor) = long.view(11, mask_none);
            assert!(width(&shown) <= 11 && cursor < 11, "{shown} {cursor}");
            typed(&mut long, &[Key::Left]);
        }
        assert_eq!(long.view(11, mask_none), ("李李李李李".into(), 0));
    }

    #[test]
    fn keys_survive_byte_by_byte_splits_and_esc_bursts() {
        let raw = b"\x1b[A\x1b[1;5B\x1bOC\x1b[3~\x1b[H\xe6\x9d\x8e\r\x03\x15";
        let wanted = [
            Key::Up,
            Key::Down,
            Key::Right,
            Key::Delete,
            Key::Home,
            Key::Char('李'),
            Key::Enter,
            Key::Quit,
            Key::ClearLine,
        ];
        assert_eq!(Keys::default().feed(raw), wanted);
        let mut keys = Keys::default();
        let found: Vec<Key> = raw.iter().flat_map(|b| keys.feed(&[*b])).collect();
        assert_eq!(found, wanted);
        let mut bursts = keys.feed(&[0x1b; 12]);
        bursts.extend(keys.rest());
        assert_eq!(bursts, [Key::Esc; 12]);
        assert_eq!(keys.rest(), None);
    }

    #[test]
    fn frame_fits_every_size_and_emits_no_newlines() {
        let frame = Frame {
            badge: "installed, signature verified",
            place: "Set up · 1 of 2",
            body: vec![Line::new().plain("李".repeat(200)); BODY],
            footer: "↑↓ move   ↵ select   Esc quit",
            cursor: Some((3, 500)),
        };
        for (cols, rows) in [(160, 19), (90, 28), (80, 24), (80, 18), (78, 16), (60, 16)] {
            let shown = frame.rows(Size { cols, rows });
            assert_eq!(shown.len(), ROWS);
            assert!(shown.iter().all(|row| row.width() <= cols.min(MAX_COLS)));
            assert!(
                shown[0].text().ends_with("Set up · 1 of 2")
                    && shown[ROWS - 1].text().contains("move")
            );
        }
        for (cols, rows) in [(59, 40), (120, 15), (10, 3), (1, 1)] {
            let shown = frame.rows(Size { cols, rows });
            assert!(shown.len() <= rows && shown.iter().all(|row| row.width() <= cols));
        }
        assert!(
            !frame
                .paint(Size { cols: 80, rows: 18 }, true)
                .contains('\n')
        );
    }

    #[test]
    fn clip_and_wrap_strip_control_codes() {
        assert_eq!(
            (
                clip("李李李", 5).as_str(),
                clip("abc", 3).as_str(),
                clip("abc", 0).as_str()
            ),
            ("李李…", "abc", "")
        );
        assert_eq!(wrap("one two three", 7, 5), ["one two", "three"]);
        assert_eq!(wrap("one two three four", 5, 2), ["one", "two …"]);
        let line = Line::new().plain("ab").bold("李李\x1b[2J").clip(5);
        assert_eq!((line.text().as_str(), line.width()), ("ab李…", 5));
    }
}
