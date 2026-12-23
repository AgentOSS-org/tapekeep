#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Typed {
    Line(String),
    // why: a password that lost a letter without a word is not the one that the person knows
    Unclear,
    Nothing,
    Stop,
}

#[cfg(unix)]
pub(crate) use unix::Keyboard;
#[cfg(windows)]
pub(crate) use windows::Keyboard;

#[cfg(unix)]
mod unix {
    use std::io::{self, Write};
    use std::time::{Duration, Instant};

    use rustix::io::Errno;
    use rustix::termios::{LocalModes, OptionalActions, SpecialCodeIndex, Termios};
    use rustix::termios::{tcgetattr, tcsetattr};

    use super::Typed;
    use crate::amp::ANSWER_WITHIN;

    const REST_OF_A_PASTE: Duration = Duration::from_millis(100);
    const LONGEST_PASTE: Duration = Duration::from_secs(2);
    const AT_ONCE: Duration = Duration::from_millis(20);
    const CLOSED_AFTER: usize = 10;

    pub(crate) struct Keyboard {
        before: Termios,
        is_used: bool,
    }

    // why: what is typed or pasted too much would go to the shell, and a password must not stand there
    impl Drop for Keyboard {
        fn drop(&mut self) {
            let end = Instant::now() + LONGEST_PASTE;
            while Instant::now() < end
                && matches!(next_byte(Some(REST_OF_A_PASTE)), Ok(Some(Some(_))))
            {}
            let _ = tcsetattr(io::stdin(), OptionalActions::Flush, &self.before);
        }
    }

    impl Keyboard {
        // why: a program that Ctrl+C ends while the terminal shows no letters leaves it like that, so it reads Ctrl+C itself
        pub(crate) fn open() -> io::Result<Self> {
            let before = tcgetattr(io::stdin())?;
            let mut now = before.clone();
            now.local_modes.remove(
                LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG | LocalModes::IEXTEN,
            );
            // why: `poll` cannot wait for /dev/tty on macOS, so every read ends by itself after a tenth of a second
            now.special_codes[SpecialCodeIndex::VMIN] = 0;
            now.special_codes[SpecialCodeIndex::VTIME] = 1;
            tcsetattr(io::stdin(), OptionalActions::Now, &now)?;
            Ok(Self {
                before,
                is_used: false,
            })
        }

        pub(crate) fn line(&mut self, is_hidden: bool) -> io::Result<Typed> {
            let mut line = Line::default();
            loop {
                // why: after the first key somebody sits there, and may look for a password for a while
                let limit = (!self.is_used).then_some(ANSWER_WITHIN);
                let byte = match next_byte(limit)? {
                    None => return Ok(Typed::Nothing),
                    Some(None) => return Ok(Typed::Stop),
                    Some(Some(byte)) => byte,
                };
                self.is_used = true;
                let shown = match line.press(byte) {
                    Key::Shown => vec![byte],
                    Key::Erased(count) => b"\x08 \x08".repeat(count),
                    Key::Ignored => Vec::new(),
                    Key::End(typed) => {
                        println!();
                        return Ok(typed);
                    }
                };
                if !is_hidden {
                    let mut out = io::stdout();
                    out.write_all(&shown).and_then(|()| out.flush())?;
                }
            }
        }
    }

    fn next_byte(limit: Option<Duration>) -> io::Result<Option<Option<u8>>> {
        let began = Instant::now();
        let mut too_quick = 0;
        loop {
            let reading = Instant::now();
            let mut byte = [0];
            match rustix::io::read(io::stdin(), &mut byte) {
                Ok(0) => {}
                Ok(_) => return Ok(Some(Some(byte[0]))),
                Err(Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
            // why: a closed terminal has nothing to read either, but says so at once
            too_quick = match reading.elapsed() < AT_ONCE {
                true => too_quick + 1,
                false => 0,
            };
            if too_quick == CLOSED_AFTER {
                return Ok(Some(None));
            }
            if limit.is_some_and(|limit| began.elapsed() >= limit) {
                return Ok(None);
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Key {
        Shown,
        Erased(usize),
        Ignored,
        End(Typed),
    }

    #[derive(Default)]
    enum Escape {
        #[default]
        No,
        Began,
        Inside,
    }

    #[derive(Default)]
    struct Line {
        text: Vec<u8>,
        escape: Escape,
        has_dropped: bool,
    }

    impl Line {
        fn press(&mut self, byte: u8) -> Key {
            // why: an arrow key sends letters that nobody sees, and they must not get into a password
            match (std::mem::take(&mut self.escape), byte) {
                (Escape::Began, b'[' | b'O') => {
                    self.escape = Escape::Inside;
                    return Key::Ignored;
                }
                (Escape::Inside, 0x20..=0x3f) => {
                    self.escape = Escape::Inside;
                    return Key::Ignored;
                }
                // why: `~` ends the marks around a pasted text, and keys that change nothing at the end of a line
                (Escape::Inside, b'~') => return Key::Ignored,
                (Escape::Inside, 0x40..=0x7e) | (Escape::Began, 0x20..=0x7e) => {
                    self.has_dropped = true;
                    return Key::Ignored;
                }
                _ => {}
            }
            match byte {
                b'\r' | b'\n' => Key::End(self.end()),
                0x03 | 0x04 => Key::End(Typed::Stop),
                0x08 | 0x7f => Key::Erased(self.erase_one()),
                0x15 => {
                    let mut count = 0;
                    while self.erase_one() > 0 {
                        count += 1;
                    }
                    self.has_dropped = false;
                    Key::Erased(count)
                }
                0x1b => {
                    self.escape = Escape::Began;
                    Key::Ignored
                }
                0..0x20 => {
                    self.has_dropped = true;
                    Key::Ignored
                }
                _ => {
                    self.text.push(byte);
                    Key::Shown
                }
            }
        }

        fn end(&mut self) -> Typed {
            match String::from_utf8(std::mem::take(&mut self.text)) {
                Ok(text) if !self.has_dropped => Typed::Line(text),
                _ => Typed::Unclear,
            }
        }

        // why: a letter such as `ö` is more than one byte
        fn erase_one(&mut self) -> usize {
            while let Some(byte) = self.text.pop() {
                if byte & 0b1100_0000 != 0b1000_0000 {
                    return 1;
                }
            }
            0
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn typed(keys: &str) -> Option<Typed> {
            let mut line = Line::default();
            keys.bytes().find_map(|byte| match line.press(byte) {
                Key::End(typed) => Some(typed),
                _ => None,
            })
        }

        #[test]
        fn keys_make_a_line() {
            for (keys, line) in [
                ("abc\n", "abc"),
                ("abc\r", "abc"),
                ("\n", ""),
                ("ab\x7f\x08\x08c\n", "c"),
                ("aö\x7fü\n", "aü"),
                ("wrong\x15right\n", "right"),
                ("a\x1b[3~b\n", "ab"),
                ("a\tb\x15right\n", "right"),
                ("\x1b[200~pasted text\x1b[201~\n", "pasted text"),
            ] {
                assert_eq!(typed(keys), Some(Typed::Line(line.into())), "{keys:?}");
            }
            for stop in ["\x03", "abc\x03", "\x04", "\x1b\x03"] {
                assert_eq!(typed(stop), Some(Typed::Stop), "{stop:?}");
            }
            for unclear in [
                "a\tb\n",
                "a\x1b[Ab\n",
                "a\x1bOPb\n",
                "a\x1b[1;5Cb\n",
                "a\x1bxb\n",
            ] {
                assert_eq!(typed(unclear), Some(Typed::Unclear), "{unclear:?}");
            }
            let mut line = Line::default();
            assert_eq!(line.press(0xf6), Key::Shown);
            assert_eq!(line.press(b'\n'), Key::End(Typed::Unclear));
            assert_eq!(typed("abc"), None);
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::process::{Command, Stdio};
    use std::sync::mpsc::channel;

    use super::Typed;
    use crate::amp::ANSWER_WITHIN;

    // why: `Out.Write` goes past the transcripts that some companies keep of PowerShell, and what was pasted too much must not reach the shell
    const READ_HIDDEN: &str = "$ErrorActionPreference='Stop';$t='';$r=0;[Console]::TreatControlCAsInput=$true;try{while($true){$k=[Console]::ReadKey($true);$n=[int]$k.KeyChar;if($n -eq 3 -or $n -eq 4){$r=3;break}if($k.Key -eq 'Enter'){break}if($k.Key -eq 'Backspace'){if($t){$t=$t.Substring(0,$t.Length-1)}}elseif($n -eq 21){$t='';$r=0}elseif([char]::IsControl($k.KeyChar)){$r=4}else{$t+=$k.KeyChar}}do{Start-Sleep -Milliseconds 100;$m=[Console]::KeyAvailable;while([Console]::KeyAvailable){[void][Console]::ReadKey($true)}}while($m)}finally{[Console]::TreatControlCAsInput=$false}[Console]::Out.Write([BitConverter]::ToString([Text.Encoding]::UTF8.GetBytes($t)));exit $r";
    const STOPPED: i32 = 3;
    const UNCLEAR: i32 = 4;

    pub(crate) struct Keyboard;

    impl Keyboard {
        pub(crate) fn open() -> io::Result<Self> {
            Ok(Self)
        }

        pub(crate) fn line(&mut self, is_hidden: bool) -> io::Result<Typed> {
            if is_hidden { Ok(hidden()) } else { shown() }
        }
    }

    fn shown() -> io::Result<Typed> {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let read = io::stdin().read_line(&mut line);
            let _ = tx.send(read.map(|bytes| (bytes, line)));
        });
        match rx.recv_timeout(ANSWER_WITHIN) {
            Err(_) => Ok(Typed::Nothing),
            Ok(read) => read.map(|(bytes, line)| match bytes {
                0 => Typed::Stop,
                _ => Typed::Line(line.trim_end_matches(['\r', '\n']).into()),
            }),
        }
    }

    fn hidden() -> Typed {
        let asked = Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-Command", READ_HIDDEN])
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .and_then(std::process::Child::wait_with_output);
        println!();
        let Ok(asked) = asked else {
            return Typed::Nothing;
        };
        match asked.status.code() {
            Some(0) => from_hex(&asked.stdout).map_or(Typed::Nothing, Typed::Line),
            Some(STOPPED) => Typed::Stop,
            Some(UNCLEAR) => Typed::Unclear,
            _ => Typed::Nothing,
        }
    }

    fn from_hex(text: &[u8]) -> Option<String> {
        let text = std::str::from_utf8(text).ok()?.trim();
        let parts = text.split('-').filter(|part| !part.is_empty());
        let bytes: Result<Vec<_>, _> = parts.map(|part| u8::from_str_radix(part, 16)).collect();
        String::from_utf8(bytes.ok()?).ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_answer_of_powershell_is_read() {
            assert_eq!(from_hex(b"61-C3-B6").as_deref(), Some("aö"));
            assert_eq!(from_hex(b"").as_deref(), Some(""));
            assert_eq!(from_hex(b"no"), None);
        }
    }
}
