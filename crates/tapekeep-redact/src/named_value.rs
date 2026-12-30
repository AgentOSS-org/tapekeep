use std::ops::Range;

const LONGEST_VALUE: usize = 1024;
pub(crate) const SHORTEST_NAMED: usize = 8;

// why: a value in quotes can hold spaces and commas, and one without quotes a comma, so no pattern can tell where it ends
pub(crate) fn find(
    text: &str,
    name: Range<usize>,
    found: Range<usize>,
    is_json: bool,
    is_placeholder: &dyn Fn(&str) -> bool,
) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let has_quote = matches!(bytes.get(found.end.checked_sub(1)?)?, b'"' | b'\'');
    let start = if has_quote { found.end } else { found.start };
    let whole = if has_quote {
        in_quotes(text, found, start, is_json)
    } else {
        without_quotes(text, name, found, is_placeholder)
    };
    let first_part = || start..plain_end(bytes, start);
    whole
        .filter(|value| is_long(&text[value.clone()]) && !is_reference(&text[value.clone()]))
        .or_else(|| Some(first_part()).filter(|value| is_long(&text[value.clone()])))
}

fn is_long(value: &str) -> bool {
    value.trim().chars().count() >= SHORTEST_NAMED
}

fn plain_end(bytes: &[u8], from: usize) -> usize {
    from + bytes[from..].iter().take_while(|b| is_plain(**b)).count()
}

fn backslashes_before(text: &[u8], at: usize) -> usize {
    let run = text[..at].iter().rev();
    run.take_while(|b| **b == b'\\').count()
}

// why: in JSON a quote stands as \", and in JSON inside of JSON as \\\", so the number of backslashes tells which quotes belong together
fn is_same_quote(run: usize, of_opening: usize) -> bool {
    run >= of_opening && ((run - of_opening) / (of_opening + 1)).is_multiple_of(2)
}

// why: there the end of a line is an n behind a backslash, and "\\n" with two of them is only text
fn is_escaped_line_end(sign: u8, run: usize, level: usize) -> bool {
    matches!(sign, b'n' | b'r') && run % (level + 1) == level.div_ceil(2)
}

pub(crate) fn in_quotes(
    text: &str,
    quote: Range<usize>,
    from: usize,
    is_json: bool,
) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let mark = *bytes.get(quote.end.checked_sub(1)?)?;
    let of_opening = quote.len() - 1;
    let ends_string = |at: usize, run: usize| is_json && bytes[at] == b'"' && run == 0;
    if ends_string(quote.end - 1, of_opening) || is_closing(bytes, &quote, from, is_json) {
        return None;
    }
    let level = of_opening.max(1);
    let has_level = of_opening > 0 || is_json;
    let mut may_be_next_line = false;
    let mut run = 0;
    let last = bytes.len().min(from + LONGEST_VALUE);
    for at in from..last {
        match bytes[at] {
            b'\\' => {
                run += 1;
                continue;
            }
            b'\n' | b'\r' => return None,
            sign if run > 0 && is_escaped_line_end(sign, run, level) => {
                if has_level {
                    return None;
                }
                may_be_next_line = mark == b'\'';
            }
            _ if ends_string(at, run) => return Some(from..at),
            sign if sign == mark && run < of_opening => return Some(from..at - run),
            sign if sign == mark && is_same_quote(run, of_opening) => {
                let next = bytes.get(at + 1);
                let goes_on = may_be_next_line && next.is_some_and(u8::is_ascii_alphanumeric);
                return (!goes_on).then_some(from..at - of_opening);
            }
            _ => {}
        }
        run = 0;
    }
    (last == bytes.len()).then_some(from..last)
}

// why: in "password=" + word the quote after the name ends a text, and what follows is code. In "password='" + word it is the next one
fn is_closing(bytes: &[u8], quote: &Range<usize>, from: usize, is_json: bool) -> bool {
    let mark = bytes[quote.end - 1];
    let escaped = bytes[from..].iter().take_while(|b| **b == b'\\').count();
    let (ends_text, level) = match bytes.get(from + escaped) {
        Some(next) if b"'\"`".contains(next) && *next != mark => (*next, escaped),
        None => (mark, quote.len() - 1),
        Some(next)
            if escaped == 0 && (next.is_ascii_whitespace() || b"+,;.)]}&|>:%?".contains(next)) =>
        {
            (mark, quote.len() - 1)
        }
        Some(_) => return false,
    };
    let has_escapes = quote.len() > 1 || is_json || mark == b'\'';
    let ends_line = |at: usize| {
        let run = backslashes_before(bytes, at);
        bytes[at] == b'\n'
            || has_escapes
                && run > 0
                && is_escaped_line_end(bytes[at], run, (quote.len() - 1).max(1))
    };
    let first = quote.start.saturating_sub(LONGEST_VALUE);
    let line_start = (first..quote.start).rfind(|at| ends_line(*at));
    let line_start = line_start.map_or(first, |at| at + 1);
    let is_letter = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_alphabetic);
    let before = (line_start..quote.start).filter(|at| {
        let is_apostrophe =
            bytes[*at] == b'\'' && *at > 0 && is_letter(at - 1) && is_letter(at + 1);
        bytes[*at] == ends_text
            && !is_apostrophe
            && is_same_quote(backslashes_before(bytes, *at), level)
    });
    before.count() % 2 == 1
}

// why: these name the place of a secret, or the command that gets it
pub(crate) fn is_reference(value: &str) -> bool {
    let value = value.trim();
    if let Some(name) = value.strip_prefix('$')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_{}".contains(&b))
    {
        return true;
    }
    value.starts_with("$(")
        || value.starts_with('`')
        || value.ends_with("}}") && (value.starts_with("{{") || value.starts_with("${{"))
}

pub(crate) fn is_variable(value: &str) -> bool {
    let mut signs = value.trim_start().bytes();
    match signs.next() {
        Some(b'$') => signs
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b"_{(".contains(&b)),
        Some(b'%') => value.trim_end().len() > 2 && value.trim_end().ends_with('%'),
        _ => false,
    }
}

// why: in "<your password>" or "****" there is nothing to hide
pub(crate) fn is_slot(value: &str) -> bool {
    let value = value.trim();
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b" _-.".contains(&b);
    let inside = value.strip_prefix('<').and_then(|v| v.strip_suffix('>'));
    let mut signs = value.chars();
    let first = signs.next();
    inside.is_some_and(|name| name.bytes().all(is_name))
        || first.is_some_and(|c| "*•.xX".contains(c)) && signs.all(|c| Some(c) == first)
}

pub(crate) fn is_placeholder_word(value: &str) -> bool {
    const WORDS: [&str; 36] = [
        "true",
        "false",
        "none",
        "null",
        "undefined",
        "string",
        "text",
        "number",
        "boolean",
        "object",
        "prompt",
        "secret",
        "secrets",
        "password",
        "passwd",
        "passphrase",
        "token",
        "tokens",
        "hidden",
        "masked",
        "redacted",
        "required",
        "optional",
        "missing",
        "invalid",
        "unknown",
        "example",
        "changeme",
        "unset",
        "empty",
        "default",
        "value",
        "stdin",
        "file",
        "your-password",
        "your_password",
    ];
    WORDS
        .iter()
        .any(|word| value.trim().eq_ignore_ascii_case(word))
}

// why: PWD=/home/me/project is the working folder, and $(pwd) the command that prints it
pub(crate) fn is_no_place(value: &str) -> bool {
    let value = value.trim();
    let bytes = value.as_bytes();
    let has_drive = bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && matches!(bytes.get(2), Some(b'/' | b'\\'));
    let is_path = has_drive
        || ["/", "~", "./", "../", "\\"]
            .iter()
            .any(|s| value.starts_with(s));
    let is_shell_name =
        bytes.first() == Some(&b'$') && bytes.get(1).is_some_and(u8::is_ascii_alphabetic);
    !is_path
        && !is_shell_name
        && !is_reference(value)
        && !is_variable(value)
        && !is_slot(value)
        && !is_placeholder_word(value)
}

// why: "pass" and "pwd" are names in much code too, so there only what no word or expression looks like is a password
pub(crate) fn is_like_a_password(value: &str) -> bool {
    let has = |kind: fn(u8) -> bool| value.bytes().any(kind);
    let is_folder = value.contains('/')
        && !has(|b| !(b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-./".contains(&b)));
    has(|b| b.is_ascii_alphabetic())
        && has(|b| b.is_ascii_digit() || b"!@#$%^".contains(&b))
        && !has(|b| b.is_ascii_whitespace() || b"()[]{}<>".contains(&b))
        && !["::", "//"].iter().any(|sign| value.contains(sign))
        && !value.starts_with([':', '='])
        && !is_folder
}

pub(crate) fn is_like_a_key(value: &str) -> bool {
    let is_short_option = value.starts_with('-') && value.len() < 16;
    let is_path = ["./", "../", "~/"].iter().any(|s| value.starts_with(s))
        || value.strip_prefix('/').is_some_and(|path| {
            path.split_once('/').is_some_and(|(folder, _)| {
                folder.len() > 1 && folder.bytes().all(|b| b.is_ascii_lowercase())
            })
        });
    let is_call = value.split_once('(').is_some_and(|(name, _)| {
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:".contains(&b))
    });
    !is_short_option
        && !is_path
        && !is_call
        && !["--", "$", "{", "[", "<", "%", ":", "&", "id=", "AWS4-HMAC-"]
            .iter()
            .any(|s| value.starts_with(s))
        && !is_slot(value)
}

// why: all lines of a YAML block that stand as far to the right as its first line belong to the value
pub(crate) fn block(text: &str, start: usize) -> Range<usize> {
    const BLANK: [char; 2] = [' ', '\t'];
    let before = text[..start].trim_end_matches(BLANK);
    let indent = start - before.len();
    let is_escaped = !before.ends_with('\n');
    let sign = before.len().saturating_sub(1);
    let line_break = &before[sign - backslashes_before(before.as_bytes(), sign)..];
    let (mut end, mut from) = (start, start);
    loop {
        let rest = &text[from..];
        let stop = rest.find(line_break).unwrap_or(rest.len());
        let quote = rest[..stop].find('"').filter(|_| is_escaped);
        let line = rest[..quote.unwrap_or(stop)].trim_end_matches([' ', '\t', '\r', '\\']);
        if !line.is_empty() {
            end = from + line.len();
        }
        if quote.is_some() || stop == rest.len() {
            break;
        }
        let next = &rest[stop + line_break.len()..];
        let shown = next.trim_start_matches(BLANK);
        let is_blank =
            shown.is_empty() || shown.starts_with(['\n', '\r']) || shown.starts_with(line_break);
        if next.len() - shown.len() < indent && !is_blank {
            break;
        }
        from = text.len() - next.len();
    }
    start..end
}

fn is_plain(b: u8) -> bool {
    !b.is_ascii_whitespace() && !b"'\",;`\\".contains(&b)
}

// why: a rule finds the value up to the first sign that can end it, and in many passwords that sign is a part of them
fn without_quotes(
    text: &str,
    name: Range<usize>,
    first: Range<usize>,
    is_placeholder: &dyn Fn(&str) -> bool,
) -> Option<Range<usize>> {
    if is_placeholder(&text[first.clone()]) {
        return None;
    }
    let bytes = text.as_bytes();
    // why: in JSON the line before can end in \n, and the n then looks like the first letter of the name
    let has_escape = text[..name.start].ends_with('\\') && b"nrt".contains(&bytes[name.start]);
    let name = name.start + usize::from(has_escape)..name.end;
    let has_line = begins_line(&text[..name.start]);
    let is_variable = !bytes[name.clone()].iter().any(u8::is_ascii_lowercase)
        && bytes[..name.end].ends_with(b"=");
    let mut end = first.end;
    let mut has_semicolon = false;
    while let Some((next, is_semicolon)) = next_part(bytes, end) {
        if next - first.start > LONGEST_VALUE {
            break;
        }
        // why: in a shell the next command stands after it
        if is_semicolon && !has_semicolon && !(has_line && ends_line(bytes, end_of(bytes, end))) {
            break;
        }
        has_semicolon |= is_semicolon;
        end = next;
    }
    let is_whole_line = has_line && ends_line(bytes, end);
    let goes_on = is_long(&text[first.clone()]) || is_variable || is_whole_line;
    (end > first.end && goes_on).then_some(first.start..end)
}

fn end_of(bytes: &[u8], from: usize) -> usize {
    let mut end = from;
    while let Some((next, _)) = next_part(bytes, end)
        && end - from <= LONGEST_VALUE
    {
        end = next;
    }
    end
}

fn next_part(bytes: &[u8], at: usize) -> Option<(usize, bool)> {
    let count =
        |from: usize, is: fn(u8) -> bool| bytes[from..].iter().take_while(|b| is(**b)).count();
    match *bytes.get(at)? {
        b',' | b';' => {
            let dividers = count(at, |b| b == b',' || b == b';');
            let from = at + dividers;
            let end = plain_end(bytes, from);
            let is_semicolon = bytes[at..from].contains(&b';');
            (end > from && !is_next_name(&bytes[from..end])).then_some((end, is_semicolon))
        }
        b'\\' => {
            let from = at + count(at, |b| b == b'\\');
            let sign = *bytes.get(from)?;
            // why: these are the escapes of JSON, so they can also be the end of the line or of the text
            let can_end = b"nrtbfu\"'`\n\r".contains(&sign);
            (!can_end && sign.is_ascii()).then(|| (plain_end(bytes, from + 1), false))
        }
        b'\'' | b'"' | b'`' => {
            let before = at.checked_sub(1).map(|n| bytes[n])?;
            let next = *bytes.get(at + 1)?;
            let is_inside = !b"([{<=,+".contains(&before)
                && (next.is_ascii_alphanumeric() || b"@#%^&*!_?~$".contains(&next));
            is_inside.then(|| (plain_end(bytes, at + 1), false))
        }
        _ => None,
    }
}

fn is_next_name(part: &[u8]) -> bool {
    let name = part
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || b"_.-".contains(b))
        .count();
    name > 0
        && matches!(part.get(name), Some(b'=' | b':'))
        && part.get(name + 1).is_none_or(|b| *b != b'=')
        && !part[name..].iter().all(|b| *b == b'=')
}

fn begins_line(before: &str) -> bool {
    let before = before.trim_end_matches([' ', '\t']);
    let before = before.strip_suffix("export").unwrap_or(before);
    let before = before.trim_end_matches([' ', '\t', '-']);
    before.is_empty() || before.ends_with(['\n', '\r', '"', '\'']) || before.ends_with("\\n")
}

fn ends_line(bytes: &[u8], at: usize) -> bool {
    match bytes.get(at) {
        None | Some(b'\n' | b'\r' | b'"' | b'\'') => true,
        Some(b'\\') => {
            let from = at + bytes[at..].iter().take_while(|b| **b == b'\\').count();
            matches!(bytes.get(from), Some(b'n' | b'r' | b'"'))
        }
        _ => false,
    }
}
