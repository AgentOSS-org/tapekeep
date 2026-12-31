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

pub(crate) fn cut(batch: BatchEnvelope) -> Result<Vec<Piece>, serde_json::Error> {
    cut_at(PIECE_BYTES, batch)
}

fn cut_at(limit: usize, mut batch: BatchEnvelope) -> Result<Vec<Piece>, serde_json::Error> {
    let events = std::mem::take(&mut batch.events);
    let mut groups: Vec<(Vec<EventRecord>, u64)> = vec![(Vec::new(), 0)];
    let mut size = 0usize;
    for mut event in events {
        let shortened = u64::from(shorten(&mut event)?);
        let bytes = json_len(&event)?;
        if size > 0 && size + bytes > limit {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::collection::{btree_set, vec};
    use proptest::prelude::*;
    use tapekeep_schema::{EventKind, HarnessKind, RedactionProof, WIRE_SCHEMA_VERSION};

    use super::*;
    use crate::collector::divide;

    fn session(n: u8) -> SessionUpsert {
        SessionUpsert {
            session_uid: format!("ses_{n}"),
            harness: HarnessKind::ClaudeCode,
            external_session_id: n.to_string(),
            parent_session_uid: None,
            parent_link: None,
            parent_call_id: None,
            title: Some(format!("chat {n}")),
            repo_slug: None,
            git_branch: None,
            cwd_hash: None,
            primary_model: None,
            visibility: None,
            title_from_tool: false,
            started_at: chrono::DateTime::UNIX_EPOCH,
        }
    }

    fn batch(sessions: &BTreeSet<u8>, events: &[(u8, String)]) -> BatchEnvelope {
        let event = |(n, (session, text)): (i64, &(u8, String))| EventRecord {
            event_uid: format!("evt_{n}"),
            session_uid: format!("ses_{session}"),
            seq_num: n,
            parent_event_uid: None,
            event_kind: EventKind::UserMsg,
            role: None,
            model: None,
            occurred_at: chrono::DateTime::UNIX_EPOCH,
            text_body: text.clone(),
            tool_call: None,
            usage: None,
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: "{}".into(),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        };
        BatchEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            client_id: "cli_test".into(),
            host_label: "laptop".into(),
            redaction_proof: RedactionProof {
                checked: true,
                redactor_version: "test".into(),
                ruleset_sha256: "a".repeat(64),
                counts: BTreeMap::from([("env_secret".into(), 2)]),
            },
            sessions: sessions.iter().copied().map(session).collect(),
            events: (0..).zip(events).map(event).collect(),
        }
    }

    fn check(whole: &BatchEnvelope, pieces: &[BatchEnvelope]) -> Result<(), TestCaseError> {
        let events: Vec<_> = pieces.iter().flat_map(|p| p.events.clone()).collect();
        prop_assert_eq!(&events, &whole.events);
        for (n, piece) in pieces.iter().enumerate() {
            let named =
                |s: &&SessionUpsert| piece.events.iter().any(|e| e.session_uid == s.session_uid);
            let nowhere = |s: &&SessionUpsert| {
                n == 0 && whole.events.iter().all(|e| e.session_uid != s.session_uid)
            };
            let expected: BTreeMap<_, _> = whole
                .sessions
                .iter()
                .filter(|s| named(s) || nowhere(s))
                .map(|s| (&s.session_uid, s))
                .collect();
            let found: BTreeMap<_, _> =
                piece.sessions.iter().map(|s| (&s.session_uid, s)).collect();
            prop_assert_eq!(found.len(), piece.sessions.len(), "a session comes twice");
            prop_assert_eq!(found, expected);

            let mut proof = whole.redaction_proof.clone();
            if n > 0 {
                proof.counts.clear();
            }
            let rest = BatchEnvelope {
                redaction_proof: proof,
                sessions: piece.sessions.clone(),
                events: piece.events.clone(),
                ..whole.clone()
            };
            prop_assert_eq!(piece, &rest);
        }
        Ok(())
    }

    // why: the batch never names session 5, so some events belong to a session it does not hold
    fn sessions() -> impl Strategy<Value = BTreeSet<u8>> {
        btree_set(0u8..5, 0..5)
    }

    fn events() -> impl Strategy<Value = Vec<(u8, String)>> {
        vec((0u8..6, "\\PC{0,60}"), 0..24)
    }

    proptest! {
        #[test]
        fn pieces_hold_every_event_once_in_order_with_its_session(
            sessions in sessions(),
            events in events(),
            limit in 1usize..6000,
        ) {
            let whole = batch(&sessions, &events);
            let pieces: Vec<_> = cut_at(limit, whole.clone())?
                .into_iter()
                .map(|p| p.batch)
                .collect();
            check(&whole, &pieces)?;
            for piece in &pieces {
                let sizes = piece.events.iter().map(json_len);
                let bytes = sizes.sum::<Result<usize, _>>()?;
                prop_assert!(bytes <= limit || piece.events.len() == 1, "{} bytes", bytes);
                prop_assert!(!piece.events.is_empty() || events.is_empty());
            }
        }

        #[test]
        fn a_refused_upload_is_split_without_losing_anything(
            sessions in sessions(),
            events in events(),
            at in any::<prop::sample::Index>(),
        ) {
            let whole = batch(&sessions, &events);
            let mut shell = whole.clone();
            let mut first = std::mem::take(&mut shell.events);
            let second = first.split_off(at.index(events.len() + 1));
            check(&whole, &regroup(shell, vec![first, second]))?;
        }

        #[test]
        fn sharing_out_an_upload_keeps_each_session_with_its_events(
            sessions in sessions(),
            events in events(),
            allowed in sessions(),
        ) {
            let whole = batch(&sessions, &events);
            let may_go = |uid: &str| {
                let is = |n: &&u8| uid == format!("ses_{n}");
                sessions.iter().any(|n| is(&n)) && allowed.iter().any(|n| is(&n))
            };
            let (go, stay) = divide(whole.clone(), |s| may_go(&s.session_uid));
            for (part, goes) in [(&go, true), (&stay, false)] {
                let mut expected = whole.clone();
                expected.sessions.retain(|s| may_go(&s.session_uid) == goes);
                expected.events.retain(|e| may_go(&e.session_uid) == goes);
                prop_assert_eq!(part, &expected);
            }
        }
    }
}
