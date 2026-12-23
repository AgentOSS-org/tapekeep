use std::collections::BTreeSet;
use std::io::{self, Write};

use tapekeep_schema::{BatchEnvelope, EventRecord, MAX_SINGLE_EVENT_RAW_BYTES, SessionUpsert};

pub(crate) const PIECE_BYTES: usize = 4 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = 12 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Piece {
    pub batch: BatchEnvelope,
    pub shortened: u64,
}

struct Counter(usize);

impl Write for Counter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json_len<T: serde::Serialize>(value: &T) -> Result<usize, serde_json::Error> {
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

fn left_out(bytes: usize) -> String {
    format!("[Tapekeep left out {bytes} bytes: this entry was too large to save]")
}

fn shorten(event: &mut EventRecord) -> Result<bool, serde_json::Error> {
    let raw = event.raw_verbatim_json.len();
    if raw <= MAX_SINGLE_EVENT_RAW_BYTES && json_len(event)? <= MAX_EVENT_BYTES {
        return Ok(false);
    }
    event.raw_verbatim_json = serde_json::json!({ "tapekeep_left_out_bytes": raw }).to_string();
    if event.text_body.len() > MAX_TEXT_BYTES {
        event.text_body = left_out(event.text_body.len());
    }
    if json_len(event)? > MAX_EVENT_BYTES {
        event.files_touched.clear();
        if let Some(call) = &mut event.tool_call {
            call.error_summary = call.error_summary.as_ref().map(|s| left_out(s.len()));
        }
    }
    Ok(true)
}

pub(crate) fn cut(mut batch: BatchEnvelope) -> Result<Vec<Piece>, serde_json::Error> {
    let events = std::mem::take(&mut batch.events);
    let mut groups: Vec<(Vec<EventRecord>, u64)> = vec![(Vec::new(), 0)];
    let mut size = 0usize;
    for mut event in events {
        let shortened = u64::from(shorten(&mut event)?);
        let bytes = json_len(&event)?;
        if size > 0 && size + bytes > PIECE_BYTES {
            groups.push((Vec::new(), 0));
            size = 0;
        }
        size += bytes;
        if let Some((group, count)) = groups.last_mut() {
            group.push(event);
            *count += shortened;
        }
    }
    let (events, shortened) = groups.into_iter().unzip::<_, _, Vec<_>, Vec<_>>();
    Ok(regroup(batch, events)
        .into_iter()
        .zip(shortened)
        .map(|(batch, shortened)| Piece { batch, shortened })
        .collect())
}

// why: the server files an event whose session it was never told about under an unnamed one
pub(crate) fn regroup(
    mut shell: BatchEnvelope,
    groups: Vec<Vec<EventRecord>>,
) -> Vec<BatchEnvelope> {
    let all: BTreeSet<&str> = groups
        .iter()
        .flatten()
        .map(|e| e.session_uid.as_str())
        .collect();
    let (named, unnamed): (Vec<SessionUpsert>, Vec<SessionUpsert>) =
        std::mem::take(&mut shell.sessions)
            .into_iter()
            .partition(|s| all.contains(s.session_uid.as_str()));
    let mut unnamed = Some(unnamed);
    let mut out = Vec::with_capacity(groups.len());
    for events in groups {
        let mine: BTreeSet<&str> = events.iter().map(|e| e.session_uid.as_str()).collect();
        let mut sessions: Vec<SessionUpsert> = named
            .iter()
            .filter(|s| mine.contains(s.session_uid.as_str()))
            .cloned()
            .collect();
        sessions.extend(unnamed.take().into_iter().flatten());
        let mut batch = BatchEnvelope {
            sessions,
            events,
            ..shell.clone()
        };
        if !out.is_empty() {
            batch.redaction_proof.counts.clear();
        }
        out.push(batch);
    }
    out
}
