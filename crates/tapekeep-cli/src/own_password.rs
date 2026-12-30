use std::io::{self, Write};

use tapekeep_schema::account::{MIN_PASSWORD_BYTES, is_valid_handle};

use crate::keyboard::{Keyboard, Typed};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    // why: without a password of their own, the person gets a random one
    Of(String, Option<String>),
    NobodyThere,
    Stopped,
}

const UNCLEAR: &str =
    "    One of the keys cannot be used in a password (such as Tab or an arrow). Try again.";

pub(crate) fn choose(suggested: &str, is_typed: bool) -> io::Result<Choice> {
    let Ok(mut keyboard) = Keyboard::open() else {
        return Ok(Choice::NobodyThere);
    };
    let read = |is_hidden| Ok(keyboard.line(is_hidden).unwrap_or(Typed::Nothing));
    ask(suggested, is_typed, &mut io::stdout(), read)
}

fn ask(
    suggested: &str,
    is_typed: bool,
    out: &mut impl Write,
    mut read: impl FnMut(bool) -> io::Result<Typed>,
) -> io::Result<Choice> {
    writeln!(out, "\n  Local dashboard login")?;
    let handle = match is_typed {
        true => suggested.to_string(),
        false => match ask_name(suggested, out, &mut read)? {
            Ok(handle) => handle,
            Err(nobody_or_stopped) => return Ok(nobody_or_stopped),
        },
    };
    loop {
        write!(
            out,
            "    Password ({MIN_PASSWORD_BYTES}+ chars, hidden; Enter to generate): "
        )?;
        out.flush()?;
        let password = match read(true)? {
            Typed::Line(typed) if typed.is_empty() => return Ok(Choice::Of(handle, None)),
            Typed::Line(typed) => typed,
            Typed::Unclear => {
                writeln!(out, "{UNCLEAR}")?;
                continue;
            }
            Typed::Nothing => {
                writeln!(out)?;
                return Ok(Choice::Of(handle, None));
            }
            Typed::Stop => return Ok(Choice::Stopped),
        };
        if password.len() < MIN_PASSWORD_BYTES {
            writeln!(
                out,
                "    Password is too short (minimum {MIN_PASSWORD_BYTES} characters)."
            )?;
            continue;
        }
        write!(out, "    Confirm password: ")?;
        out.flush()?;
        match read(true)? {
            Typed::Line(again) if again == password => {
                return Ok(Choice::Of(handle, Some(password)));
            }
            Typed::Stop => return Ok(Choice::Stopped),
            Typed::Unclear => writeln!(out, "{UNCLEAR}")?,
            Typed::Line(_) | Typed::Nothing => {
                writeln!(out, "    Passwords do not match. Try again.")?;
            }
        }
    }
}

fn ask_name(
    suggested: &str,
    out: &mut impl Write,
    read: &mut impl FnMut(bool) -> io::Result<Typed>,
) -> io::Result<Result<String, Choice>> {
    loop {
        write!(out, "    Username [{suggested}]: ")?;
        out.flush()?;
        let typed = match read(false)? {
            Typed::Line(typed) => typed.trim().to_ascii_lowercase(),
            // why: no name has a space, so it gets the line about what a name can have
            Typed::Unclear => " ".into(),
            Typed::Nothing => {
                writeln!(out, "\n  No answer; Tapekeep will choose for you.")?;
                return Ok(Err(Choice::NobodyThere));
            }
            Typed::Stop => return Ok(Err(Choice::Stopped)),
        };
        if typed.is_empty() {
            return Ok(Ok(suggested.to_string()));
        }
        // why: the server's program takes a name with a dash in front for an option
        if is_valid_handle(&typed) && !typed.starts_with('-') {
            return Ok(Ok(typed));
        }
        writeln!(
            out,
            "    Use 2 to 32 characters: a-z, 0-9, '.', '_', or '-' (cannot start with '-')."
        )?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answers(is_typed: bool, lines: &[&str]) -> (Choice, String) {
        let mut lines = lines.iter();
        let mut out = Vec::new();
        let choice = ask("kwalsh", is_typed, &mut out, |_| {
            Ok(match lines.next().copied() {
                None => Typed::Nothing,
                Some("^C") => Typed::Stop,
                Some("Tab") => Typed::Unclear,
                Some(line) => Typed::Line(line.into()),
            })
        });
        assert!(lines.next().is_none());
        (choice.unwrap(), String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_person_chooses_a_name_and_a_password() {
        let of = |handle: &str, password: Option<&str>| {
            Choice::Of(handle.into(), password.map(Into::into))
        };
        let long = "correct horse";
        for (is_typed, lines, wanted) in [
            (false, &["", ""][..], of("kwalsh", None)),
            (false, &[" Maria.W ", long, long], of("maria.w", Some(long))),
            (
                false,
                &["a", "a b", "-ok", "o-k", long, long],
                of("o-k", Some(long)),
            ),
            (
                false,
                &["", "short", long, "other", long, long],
                of("kwalsh", Some(long)),
            ),
            (false, &["", "ööööö", "ööööö"], of("kwalsh", Some("ööööö"))),
            (true, &[long, long], of("kwalsh", Some(long))),
            (
                false,
                &["Tab", "kim", "Tab", long, "Tab", long, long],
                of("kim", Some(long)),
            ),
            (false, &[], Choice::NobodyThere),
            (false, &["kim"], of("kim", None)),
            (false, &["^C"], Choice::Stopped),
            (false, &["", "^C"], Choice::Stopped),
            (false, &["", long, "^C"], Choice::Stopped),
        ] {
            let (choice, shown) = answers(is_typed, lines);
            assert_eq!(choice, wanted, "{lines:?}");
            assert!(
                !shown.contains(long) && !shown.contains("short\n"),
                "{shown}"
            );
        }
    }
}
