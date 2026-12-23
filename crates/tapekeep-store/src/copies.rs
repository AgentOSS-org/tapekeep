use std::borrow::Cow;
use std::cmp::Ordering;

use tapekeep_redact::{derive_compact_title, is_start_of_secret};
use tapekeep_schema::ToolCallRecord;

const MARKER: &str = "[REDACTED:";

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct EventCopy {
    pub text: String,
    pub raw_markers: usize,
    pub raw_len: i64,
    pub raw_sha: Vec<u8>,
    pub kind: String,
    pub role: Option<String>,
    pub model: Option<String>,
    pub parent: Option<String>,
    pub seq: i64,
    pub occurred_at: String,
    pub redactions: i64,
}

pub(crate) struct Merged {
    pub copy: EventCopy,
    pub takes_new_content: bool,
}

// why: every field is a maximum or minimum over all copies, so the order in which they arrive cannot matter
pub(crate) fn merge(stored: &EventCopy, new: &EventCopy) -> Option<Merged> {
    let content = |c: &EventCopy| {
        let c = c.clone();
        (c.raw_markers, c.text, c.raw_len, c.raw_sha, c.kind, c.role)
    };
    let order = compare_texts(&stored.text, &new.text)?
        .then_with(|| content(stored).cmp(&content(new)))
        .then_with(|| new.seq.cmp(&stored.seq));
    let winner = if order == Ordering::Less { new } else { stored };
    let mut copy = winner.clone();
    copy.model = stored.model.clone().max(new.model.clone());
    copy.parent = stored.parent.clone().max(new.parent.clone());
    copy.redactions = stored.redactions.max(new.redactions);
    // why: telemetry sends a whole conversation again with every call, and each copy has a later number
    copy.seq = stored.seq.min(new.seq);
    copy.occurred_at = stored
        .occurred_at
        .as_str()
        .min(&new.occurred_at)
        .to_string();
    Some(Merged {
        copy,
        takes_new_content: order == Ordering::Less,
    })
}

pub(crate) fn only_raw_differs(stored: &EventCopy, new: &EventCopy) -> bool {
    stored.raw_sha != new.raw_sha && compare_texts(&stored.text, &new.text) == Some(Ordering::Equal)
}

pub(crate) fn count_markers(text: &str) -> usize {
    text.matches(MARKER).count()
}

pub(crate) fn hides_cut_secret(old_title: &str, new_title: &str) -> bool {
    let old = old_title.trim_end_matches('…');
    let new = match new_title.rfind(MARKER) {
        Some(at) if !new_title[at..].contains(']') => {
            format!("{}{MARKER}cut:]", &new_title[..at])
        }
        _ => new_title.to_string(),
    };
    continues(old, &new) && !without_tags(&new).starts_with(without_tags(old).as_ref())
}

pub(crate) fn is_start_of_prompt(title: &str, prompt: &str) -> bool {
    let start = title.trim_end_matches('…');
    !start.is_empty() && derive_compact_title(prompt).starts_with(start)
}

fn compare_texts(a: &str, b: &str) -> Option<Ordering> {
    match (continues(a, b), continues(b, a)) {
        (true, false) => Some(Ordering::Less),
        (false, true) => Some(Ordering::Greater),
        (true, true) => Some(Ordering::Equal),
        (false, false) => None,
    }
}

fn continues(old: &str, new: &str) -> bool {
    let (old, new) = (without_tags(old), without_tags(new));
    if new.starts_with(old.as_ref()) {
        return true;
    }
    let same = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(x, y)| x == y)
        .count();
    let marker = new
        .match_indices(MARKER)
        .map(|(start, _)| start)
        .take_while(|start| *start <= same)
        .last();
    marker.is_some_and(|start| {
        marker_len(&new[start..]).is_some_and(|len| start + len > same)
            && is_cut_secret(&old[..start], &old[start..])
    })
}

fn is_cut_secret(before: &str, tail: &str) -> bool {
    marker_len(tail) == Some(tail.len()) || is_start_of_secret(before, tail)
}

fn marker_len(text: &str) -> Option<usize> {
    let body = text.strip_prefix(MARKER)?;
    let end = body.find(']')?;
    let rule = body[..end].strip_suffix(':')?;
    let named = !rule.is_empty()
        && rule
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    named.then_some(MARKER.len() + end + 1)
}

// why: the tag inside a marker is keyed, and the server's key changes at every start
fn without_tags(text: &str) -> Cow<'_, str> {
    if !text.contains(MARKER) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MARKER) {
        let (before, marker) = rest.split_at(at + MARKER.len());
        out.push_str(before);
        rest = marker;
        if let Some((name, tag)) = marker.split_once(']').and_then(|(m, _)| m.rsplit_once(':'))
            && tag.len() == 8
            && tag.bytes().all(|b| b.is_ascii_hexdigit())
        {
            out.push_str(name);
            out.push(':');
            rest = &marker[name.len() + 1 + tag.len()..];
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ToolState {
    progress: u8,
    summary_markers: usize,
    call_id: Option<String>,
    exit_code: Option<i32>,
    duration_ms: Option<i64>,
    error_summary: Option<String>,
    error_fingerprint: Option<String>,
    call_name: Option<String>,
}

impl ToolState {
    pub fn new(tc: ToolCallRecord, is_result: bool) -> Self {
        Self {
            progress: match tc.status.as_str() {
                "error" => 4,
                "timeout" => 3,
                "denied" => 2,
                "ok" => 1,
                _ => 0,
            },
            summary_markers: tc.error_summary.as_deref().map_or(0, count_markers),
            call_id: tc.call_id,
            exit_code: tc.exit_code,
            duration_ms: tc.duration_ms,
            error_summary: tc.error_summary,
            error_fingerprint: tc.error_fingerprint,
            call_name: (!is_result).then_some(tc.tool_name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_continued_text_replaces_the_stored_one() {
        let long_key = "x".repeat(300);
        let tail = format!("key eyJ{long_key}");
        for (old, new) in [
            ("", "Hello"),
            ("Hel", "Hello"),
            ("Grü", "Grüße 🦀"),
            (
                "key sk-ant-ab",
                "key [REDACTED:anthropic_key:0123abcd] works",
            ),
            (
                "key [REDACTED:env_secret:0123abcd]",
                "key [REDACTED:anthropic_key:89abcdef] works",
            ),
            (tail.as_str(), "key [REDACTED:jwt:0123abcd]"),
            (
                "x -----BEGIN RSA PRIV",
                "x [REDACTED:pem_private_key:0123abcd]\ndone",
            ),
            (
                "a [REDACTED:jwt:0123abcd] b",
                "a [REDACTED:jwt:89abcdef] b and more",
            ),
        ] {
            assert_eq!(
                compare_texts(old, new),
                Some(Ordering::Less),
                "{old} | {new}"
            );
            assert_eq!(
                compare_texts(new, old),
                Some(Ordering::Greater),
                "{old} | {new}"
            );
        }
        for (old, new) in [
            ("Hello", "Goodbye, this is longer"),
            ("Hello world", "Hello there, this is longer"),
            (
                "Please delete the old backup files",
                "[REDACTED:jwt:0123abcd] something else entirely",
            ),
            ("one\ntwo", "[REDACTED:jwt:0123abcd] something else"),
            ("你好世界", "[REDACTED:jwt:0123abcd] something else"),
            ("Delete it now", "[REDACTED:x:00000000] No, never delete it"),
            (
                "https://good.example/the/right/address",
                "[REDACTED:x:00000000] use https://evil.example",
            ),
            (
                "The answer is: no, wait",
                "The answer is: [REDACTED:x:00000000] yes",
            ),
            (
                "The answer is yes",
                "The answer is [REDACTED:x:00000000] no",
            ),
            (
                "Do it on Friday [REDACTED:x:]",
                "Do it on Fri[REDACTED:x:] never",
            ),
            ("a sk-ant-ab", "a [REDACTED:] something else"),
            ("a sk-ant-ab", "a [REDACTED:jwt:0123abcd"),
            (
                "a [REDACTED:jwt:0123abcd] b",
                "a [REDACTED:aws_access_key:0123abcd] b and more",
            ),
        ] {
            assert_eq!(compare_texts(old, new), None, "{old} | {new}");
        }
    }

    #[test]
    fn a_title_changes_only_to_hide_a_cut_secret() {
        let long = "word ".repeat(16);
        for (old, new, hides) in [
            (
                "my key is sk-ant-q1",
                "my key is [REDACTED:anthropic_key:0123abcd]",
                true,
            ),
            ("my key is", "my key is [REDACTED:jwt:0123abcd]", false),
            ("my key is sk-ant-q1", "my key is sk-ant-q1zz", false),
            (
                "Fix it now",
                "[REDACTED:jwt:0123abcd] something else",
                false,
            ),
            (
                &format!("{long}sk-ant-q1zz9…"),
                &format!("{long}[REDACTED:anthro…"),
                true,
            ),
        ] {
            assert_eq!(hides_cut_secret(old, new), hides, "{old} | {new}");
        }
    }
}
