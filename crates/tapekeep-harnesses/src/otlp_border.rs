use std::collections::HashMap;

use serde_json::Value;

use crate::otlp::{LONGEST_PAUSE_NANOS, Part, Record, event_message};
use crate::otlp_places::Places;

// why: two short messages can stand in the old part of a chat too, longer ones hardly
const ENOUGH_TO_KNOW: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Told {
    New,
    Repeated,
    Older,
}

pub(crate) struct Border<'a> {
    pub since: u64,
    pub session: &'a str,
    pub places: &'a mut Places,
    // why: a cut history goes on in a later request
    pub has_older: bool,
}

struct Seen {
    // why: `None` was never seen, and 0 was only ever seen in a history
    since: Option<u64>,
    is_last_place: bool,
    is_result: bool,
}

struct Message {
    parts: Vec<Seen>,
    is_new: bool,
    is_rule: bool,
    is_reply: bool,
    size: usize,
}

impl Border<'_> {
    // why: a history has no times, so what stands in it is old until something shows that it is not
    pub fn tell_apart(
        &mut self,
        record: &Record<'_>,
        messages: &[(Value, bool)],
        outputs: usize,
        only_last_output: bool,
    ) -> Vec<Vec<Told>> {
        let messages = self.look_up(record, messages);
        let (input, output) = messages.split_at(messages.len().saturating_sub(outputs));
        let anchor = self.end_of_known(input);
        let last = input.iter().rposition(|m| !m.is_rule);
        let is_open = |n: usize| anchor.is_none_or(|anchor| n < anchor);
        for (n, message) in input.iter().enumerate() {
            if is_open(n) && !message.is_rule {
                self.has_older |= match message.is_new {
                    false => !self.is_known_new(message),
                    true => Some(n) != last && message.parts.iter().any(|p| self.is_before(p)),
                };
            }
        }
        let mut told = Vec::new();
        for (n, message) in input.iter().enumerate() {
            let is_asked_now = Some(n) == last && !message.is_reply;
            let parts = message.parts.iter().map(|part| match part.since {
                None if !is_open(n) => Told::New,
                _ if !is_open(n) && message.is_new => Told::New,
                _ if !is_open(n) => Told::Repeated,
                _ if message.is_rule && self.has_older => Told::Older,
                None if message.is_rule => Told::New,
                _ if message.is_rule => Told::Repeated,
                _ if part.is_result && message.is_new => match part.since {
                    Some(since) if since >= self.since => Told::New,
                    None if !self.has_older => Told::New,
                    _ => Told::Older,
                },
                _ if !message.is_new && self.is_known_new(message) => Told::Repeated,
                _ if !message.is_new => Told::Older,
                _ if !self.has_older => Told::New,
                _ if is_asked_now && !self.is_before(part) => Told::New,
                _ => Told::Older,
            });
            told.push(parts.collect());
        }
        for (n, message) in output.iter().enumerate() {
            let is_older = only_last_output && n + 1 < output.len();
            let is_told = if is_older { Told::Older } else { Told::New };
            told.push(vec![is_told; message.parts.len()]);
        }
        told
    }

    fn look_up(&mut self, record: &Record<'_>, messages: &[(Value, bool)]) -> Vec<Message> {
        let mut nths: HashMap<(String, Option<String>), usize> = HashMap::new();
        let mut calls = HashMap::new();
        let mut seen = Vec::new();
        for (message, is_new) in messages {
            let parts = record.parts(message);
            let size = parts.iter().map(size_of).sum();
            let look = |part: Part| {
                if let Some(id) = &part.answers {
                    let known = calls.get(id).copied();
                    let known = known
                        .unwrap_or_else(|| self.places.last_told(self.session, id, record.start));
                    return Seen {
                        since: known,
                        is_last_place: true,
                        is_result: true,
                    };
                }
                let nth = nths.entry((part.key.clone(), part.content.clone()));
                let nth = *nth.and_modify(|n| *n += 1).or_insert(1);
                let content = part.content.as_deref();
                let mut find = |nth| self.places.find(self.session, &part.key, content, nth);
                let (since, is_last_place) = (find(nth), find(nth + 1).is_none());
                if let Some(id) = part.key.strip_prefix("call:") {
                    calls.insert(id.to_string(), since.or(Some(0)));
                }
                Seen {
                    since,
                    is_last_place,
                    is_result: false,
                }
            };
            let role = message["role"].as_str().unwrap_or_default();
            seen.push(Message {
                parts: parts.into_iter().map(look).collect(),
                is_new: *is_new,
                is_rule: matches!(role, "system" | "developer"),
                is_reply: matches!(role, "assistant" | "model"),
                size,
            });
        }
        seen
    }

    fn end_of_known(&self, input: &[Message]) -> Option<usize> {
        let (mut row, mut size) = (0, 0);
        for (n, message) in input.iter().enumerate().filter(|(_, m)| !m.is_rule) {
            if message.is_new || !self.is_known_new(message) {
                (row, size) = (0, 0);
                continue;
            }
            (row, size) = (row + 1, size + message.size);
            if row > 1 && size >= ENOUGH_TO_KNOW {
                return Some(n + 1);
            }
        }
        None
    }

    fn is_known_new(&self, message: &Message) -> bool {
        let is_new = |p: &Seen| p.since.is_some_and(|since| since >= self.since);
        message.parts.iter().all(is_new)
    }

    fn is_before(&self, part: &Seen) -> bool {
        let is_old = |since: u64| since > 0 && since < self.since;
        part.is_last_place && part.since.is_some_and(is_old)
    }
}

fn size_of(part: &Part) -> usize {
    let content = part.fields["content"].to_string().len();
    content + part.fields["tool_calls"].to_string().len()
}

// why: without a span nothing names the call, but its messages are written at one moment
pub(crate) fn bursts_without_span<'r, 'a>(
    records: impl Iterator<Item = &'r Record<'a>>,
) -> Vec<Vec<&'r Record<'a>>>
where
    'a: 'r,
{
    let mut bursts: Vec<Vec<&Record<'a>>> = Vec::new();
    let mut is_open = false;
    for record in records {
        if record.name == "gen_ai.choice" {
            is_open = false;
            continue;
        }
        match bursts.last_mut().filter(|_| is_open) {
            Some(burst) if burst.last().is_some_and(|r| goes_on(r, record)) => burst.push(record),
            _ => bursts.push(vec![record]),
        }
        is_open = true;
    }
    bursts
}

fn goes_on(before: &Record<'_>, record: &Record<'_>) -> bool {
    before.trace == record.trace
        && before.conversation() == record.conversation()
        && before.start.abs_diff(record.start) <= LONGEST_PAUSE_NANOS
}

pub(crate) fn as_history(burst: &[&Record<'_>], old: usize) -> History {
    let said = burst.iter().map(|r| event_message(r));
    History {
        nths: burst.iter().map(|r| r.nth).collect(),
        said: said.enumerate().map(|(n, m)| (m, n >= old)).collect(),
    }
}

pub(crate) struct History {
    pub nths: Vec<usize>,
    pub said: Vec<(Value, bool)>,
}
