#[cfg(test)]
mod queue {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::Path;

    use chrono::{TimeZone, Utc};
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::test_runner::FileFailurePersistence;
    use rusqlite::Connection;
    use tapekeep_schema::{
        BatchEnvelope, EventKind, EventRecord, HarnessKind, RedactionProof, SessionUpsert,
        WIRE_SCHEMA_VERSION, zstd_compress, zstd_decompress_bounded,
    };
    use tapekeep_spool::{
        Answer, Collector, Limits, OverflowPolicy, Queue, QueueStatus, Settled, SourceCheckpoint,
        SpoolError,
    };
    use tempfile::{tempdir, tempdir_in};

    const MIB: usize = 1024 * 1024;
    const SERVER: &str = "https://a.example";

    fn event(n: usize, body: &str) -> EventRecord {
        EventRecord {
            event_uid: format!("evt_{n}"),
            session_uid: format!("ses_{}", n % 3),
            seq_num: n as i64,
            parent_event_uid: None,
            event_kind: EventKind::UserMsg,
            role: None,
            model: None,
            occurred_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
            text_body: body.into(),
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
        }
    }

    fn batch(events: Vec<EventRecord>) -> BatchEnvelope {
        let sessions = (0..4)
            .map(|n| SessionUpsert {
                session_uid: format!("ses_{n}"),
                harness: HarnessKind::ClaudeCode,
                external_session_id: format!("{n}"),
                parent_session_uid: None,
                parent_link: None,
                parent_call_id: None,
                title: None,
                repo_slug: None,
                git_branch: None,
                cwd_hash: None,
                primary_model: None,
                visibility: None,
                title_from_tool: false,
                started_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
            })
            .collect();
        BatchEnvelope {
            schema_version: WIRE_SCHEMA_VERSION,
            client_id: "cli_test".into(),
            host_label: "laptop".into(),
            redaction_proof: RedactionProof {
                checked: true,
                redactor_version: "0.1.0".into(),
                ruleset_sha256: "a".repeat(64),
                counts: BTreeMap::from([("env_secret".into(), 2)]),
            },
            sessions,
            events,
        }
    }

    fn range(from: usize, to: usize) -> BatchEnvelope {
        batch((from..to).map(|n| event(n, "hello")).collect())
    }

    fn position(lines: usize) -> SourceCheckpoint {
        SourceCheckpoint {
            source_id: "log".into(),
            harness: "claude-code".into(),
            path: "/tmp/a.jsonl".into(),
            dev_id: 1,
            inode: 42,
            header_blake3: "abc".into(),
            byte_offset: lines as u64 * 10,
            line_num: lines as u64,
            last_rowid: 0,
            last_updated_ts: 0,
            snapshot_hash: "kept".into(),
            mtime_ns: 100,
            size_bytes: 128,
        }
    }

    fn collector(dir: &Path) -> Collector {
        Collector::open(dir, Limits::default()).unwrap().unwrap()
    }

    fn decode(payload: &[u8]) -> BatchEnvelope {
        let json = zstd_decompress_bounded(payload, 16 * MIB, usize::MAX).unwrap();
        serde_json::from_slice(&json).unwrap()
    }

    fn take_all(c: &mut Collector) -> Vec<BatchEnvelope> {
        let mut out = Vec::new();
        while let Some(u) = c.next_upload(SERVER, 0).unwrap() {
            out.push(decode(&u.payload));
            c.settle(&u, Answer::Accepted, 0).unwrap();
        }
        out
    }

    fn uids(b: &BatchEnvelope) -> Vec<String> {
        b.events.iter().map(|e| e.event_uid.clone()).collect()
    }

    fn refused(reason: &str) -> Answer {
        Answer::Refused(reason.into())
    }

    #[test]
    fn only_one_process_collects_and_the_next_can_take_over() {
        let dir = tempdir().unwrap();
        let first = collector(dir.path());
        assert!(
            Collector::open(dir.path(), Limits::default())
                .unwrap()
                .is_none()
        );
        Queue::open(dir.path(), Limits::default())
            .unwrap()
            .add(range(0, 1), "stdin", SERVER)
            .unwrap();
        drop(first);
        assert_eq!(take_all(&mut collector(dir.path())).len(), 1);
    }

    #[test]
    fn a_batch_nobody_checked_for_secrets_is_not_queued() {
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        let mut b = range(0, 1);
        b.redaction_proof.checked = false;
        let err = c
            .save(Some(b), "log", SERVER, Some(&position(1)))
            .unwrap_err();
        assert!(matches!(err, SpoolError::UnredactedBatchRefused));
        assert!(c.position("log").unwrap().is_none());
    }

    #[test]
    fn a_message_that_grew_is_queued_again_but_a_repeat_is_not() {
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        let half = || batch(vec![event(1, "Half a rep")]);
        let whole = || batch(vec![event(1, "Half a reply, now whole")]);
        for one in [half(), half(), whole(), whole()] {
            c.save(Some(one), "log", SERVER, None).unwrap();
        }
        let sent: Vec<String> = take_all(&mut c)
            .iter()
            .map(|b| b.events[0].text_body.clone())
            .collect();
        assert_eq!(sent, ["Half a rep", "Half a reply, now whole"]);
    }

    #[test]
    fn uploads_stay_small_and_keep_every_event_and_its_session() {
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        let body = "abcdefgh".repeat(20_000);
        let events: Vec<_> = (0..120).map(|n| event(n, &body)).collect();
        c.save(Some(batch(events)), "log", SERVER, Some(&position(120)))
            .unwrap();
        assert_eq!(c.position("log").unwrap(), Some(position(120)));

        let sent = take_all(&mut c);
        assert!(sent.len() >= 4);
        let all: Vec<String> = sent.iter().flat_map(uids).collect();
        let expected: Vec<String> = (0..120).map(|n| format!("evt_{n}")).collect();
        assert_eq!(all, expected);
        for b in &sent {
            assert!(serde_json::to_vec(b).unwrap().len() < 5 * MIB);
            let known: BTreeSet<_> = b.sessions.iter().map(|s| &s.session_uid).collect();
            assert!(b.events.iter().all(|e| known.contains(&e.session_uid)));
        }
        let unnamed = sent
            .iter()
            .filter(|b| b.sessions.iter().any(|s| s.session_uid == "ses_3"));
        assert_eq!(unnamed.count(), 1);
        let counted: u64 = sent
            .iter()
            .flat_map(|b| b.redaction_proof.counts.values())
            .sum();
        assert_eq!(counted, 2);
    }

    #[test]
    fn an_entry_too_big_for_any_server_is_shortened_and_counted() {
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        let mut huge = event(1, &"t".repeat(9 * MIB));
        huge.raw_verbatim_json = "r".repeat(9 * MIB);
        for _ in 0..2 {
            let b = batch(vec![event(0, "a"), huge.clone(), event(2, "b")]);
            c.save(Some(b), "log", SERVER, None).unwrap();
        }
        assert_eq!(
            QueueStatus::read(dir.path(), SERVER)
                .unwrap()
                .shortened_events,
            1
        );
        let sent = take_all(&mut c);
        assert_eq!(sent.iter().map(|b| b.events.len()).sum::<usize>(), 3);
        let kept = &sent[0].events[1];
        assert_eq!(kept.event_uid, "evt_1");
        assert!(kept.text_body.contains("left out 9437184 bytes"));
        assert!(kept.raw_verbatim_json.contains("9437184"));
    }

    #[test]
    fn a_refused_upload_is_split_until_only_the_bad_entry_is_set_aside() {
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        c.save(Some(range(0, 40)), "/logs/a.jsonl", SERVER, None)
            .unwrap();
        let mut archived = BTreeSet::new();
        while let Some(u) = c.next_upload(SERVER, 0).unwrap() {
            let b = decode(&u.payload);
            let answer = if uids(&b).iter().any(|e| e == "evt_17") {
                refused("looks like a key")
            } else {
                archived.extend(uids(&b));
                Answer::Accepted
            };
            c.settle(&u, answer, 0).unwrap();
        }
        assert_eq!(archived.len(), 39);
        let st = QueueStatus::read(dir.path(), SERVER).unwrap();
        assert_eq!((st.waiting_uploads, st.refused_events), (0, 1));
        assert_eq!(st.refused[0].path, "/logs/a.jsonl");
        assert_eq!(st.refused[0].reason, "looks like a key");
        assert!(!st.all_archived());
    }

    #[test]
    fn set_aside_entries_go_out_again_after_new_rules_or_a_new_login() {
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        c.save(Some(range(0, 1)), "log", SERVER, None).unwrap();
        let u = c.next_upload(SERVER, 0).unwrap().unwrap();
        c.settle(&u, refused("no"), 0).unwrap();
        assert!(c.next_upload(SERVER, 1000).unwrap().is_none());

        c.renew_refused(&"a".repeat(64), |_| panic!("same rules"))
            .unwrap();
        c.renew_refused(&"b".repeat(64), |b| {
            b.events[0].text_body = "[hidden]".into();
            true
        })
        .unwrap();
        let u = c.next_upload(SERVER, 1000).unwrap().unwrap();
        assert_eq!(decode(&u.payload).events[0].text_body, "[hidden]");

        c.settle(&u, Answer::NotAllowed("repo".into()), 0).unwrap();
        assert!(c.next_upload(SERVER, 1000).unwrap().is_none());
        assert_eq!(c.resume().unwrap(), 1);
        assert!(c.next_upload(SERVER, 1000).unwrap().is_some());
        assert_eq!(c.resume().unwrap(), 1, "one that waits also counts");
    }

    #[test]
    fn a_rejected_token_pauses_everything_and_ends_by_itself() {
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        for n in 0..3 {
            c.save(Some(range(n, n + 1)), "log", SERVER, None).unwrap();
        }
        let mut now = 0;
        for wait in [1000, 2000, 4000] {
            let u = c.next_upload(SERVER, now).unwrap().unwrap();
            let settled = c
                .settle(&u, Answer::TokenRejected("401".into()), now)
                .unwrap();
            assert_eq!(settled, Settled::StopRound);
            assert!(c.next_upload(SERVER, now + wait - 1).unwrap().is_none());
            now += wait;
        }
        let st = QueueStatus::read(dir.path(), SERVER).unwrap();
        assert_eq!(st.waiting_reason.as_deref(), Some("401"));
        let u = c.next_upload(SERVER, now).unwrap().unwrap();
        c.settle(&u, Answer::Accepted, now).unwrap();
        assert!(c.next_upload(SERVER, now).unwrap().is_some());
        assert!(
            QueueStatus::read(dir.path(), SERVER)
                .unwrap()
                .waiting_reason
                .is_none()
        );
    }

    #[test]
    fn one_failing_upload_does_not_hold_up_the_rest_and_a_changed_clock_does_not_either() {
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        c.save(Some(range(0, 1)), "log", SERVER, None).unwrap();
        c.save(Some(range(1, 2)), "log", SERVER, None).unwrap();
        let now = 1_000_000_000_000;
        let first = c.next_upload(SERVER, now).unwrap().unwrap();
        let later = Answer::TryLater {
            reason: "HTTP 500".into(),
            after: None,
        };
        c.settle(&first, later, now).unwrap();
        let second = c.next_upload(SERVER, now).unwrap().unwrap();
        assert_ne!(first.batch_key, second.batch_key);
        c.settle(&second, Answer::Accepted, now).unwrap();
        assert!(c.next_upload(SERVER, now).unwrap().is_none());
        let a_day_earlier = now - 86_400_000;
        assert!(c.next_upload(SERVER, a_day_earlier).unwrap().is_some());
    }

    #[test]
    fn a_full_queue_stops_reading_or_drops_and_counts() {
        let limits = |when_full| Limits {
            max_bytes: 64 * 1024,
            when_full,
        };
        let noise = |n: usize| {
            let body: String = (0..9000)
                .map(|i| {
                    tapekeep_schema::blake3_hex(format!("{n}.{i}").as_bytes())[..8].to_string()
                })
                .collect();
            batch(vec![event(n, &body)])
        };
        let dir = tempdir().unwrap();
        let mut c = Collector::open(dir.path(), limits(OverflowPolicy::BackpressurePause))
            .unwrap()
            .unwrap();
        c.save(Some(noise(0)), "log", SERVER, Some(&position(1)))
            .unwrap();
        let err = c
            .save(Some(noise(1)), "log", SERVER, Some(&position(2)))
            .unwrap_err();
        assert!(matches!(err, SpoolError::Full { .. }));
        assert_eq!(c.position("log").unwrap(), Some(position(1)));

        let dir = tempdir().unwrap();
        let mut c = Collector::open(dir.path(), limits(OverflowPolicy::DropOldest))
            .unwrap()
            .unwrap();
        c.save(Some(noise(0)), "log", SERVER, None).unwrap();
        c.save(Some(noise(1)), "log", SERVER, None).unwrap();
        assert_eq!(
            QueueStatus::read(dir.path(), SERVER)
                .unwrap()
                .dropped_events,
            1
        );
        assert_eq!(uids(&take_all(&mut c)[0]), ["evt_1"]);
    }

    #[test]
    fn looking_at_the_queue_changes_nothing() {
        let dir = tempdir().unwrap();
        assert!(
            QueueStatus::read(dir.path(), SERVER)
                .unwrap()
                .all_archived()
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        let mut c = collector(dir.path());
        c.save(Some(range(0, 5)), "log", SERVER, Some(&position(5)))
            .unwrap();
        drop(c);
        let before = fs::read(dir.path().join("client.db")).unwrap();
        let st = QueueStatus::read(dir.path(), SERVER).unwrap();
        assert_eq!(
            (st.waiting_uploads, st.waiting_events, st.logs_read),
            (1, 5, 1)
        );
        assert_eq!(fs::read(dir.path().join("client.db")).unwrap(), before);
    }

    #[test]
    fn an_upload_goes_only_to_the_server_it_was_queued_for() {
        const OTHER: &str = "https://b.example";
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        for server in [SERVER, OTHER] {
            c.save(Some(range(0, 2)), "log", server, None).unwrap();
        }
        c.save(Some(range(2, 5)), "log", "", None).unwrap();
        c.claim_rows_without_server(OTHER).unwrap();

        let mut sent = Vec::new();
        while let Some(u) = c.next_upload(OTHER, 0).unwrap() {
            let found = uids(&decode(&u.payload));
            if found.contains(&"evt_0".to_string()) {
                c.settle(&u, refused("no"), 0).unwrap();
            } else {
                sent.extend(found);
                c.settle(&u, Answer::Accepted, 0).unwrap();
            }
        }
        sent.sort();
        assert_eq!(sent, ["evt_1", "evt_2", "evt_3", "evt_4"]);

        let there = QueueStatus::read(dir.path(), OTHER).unwrap();
        assert_eq!((there.waiting_events, there.refused_events), (0, 1));
        assert_eq!(there.for_other_servers[0].server, SERVER);
        assert_eq!(there.for_other_servers[0].events, 2);
        assert_eq!(uids(&take_all(&mut c)[0]), ["evt_0", "evt_1"]);
    }

    #[test]
    fn a_row_made_without_a_server_belongs_to_the_first_one_that_claims_it() {
        const OTHER: &str = "https://b.example";
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        c.save(Some(range(0, 2)), "log", "", None).unwrap();
        c.save(Some(range(0, 2)), "stdin", SERVER, None).unwrap();
        c.save(Some(range(2, 4)), "log", "", None).unwrap();
        c.claim_rows_without_server("").unwrap();
        assert!(
            c.next_upload(OTHER, 0).unwrap().is_none(),
            "nobody claimed it"
        );
        c.claim_rows_without_server(SERVER).unwrap();
        c.claim_rows_without_server(OTHER).unwrap();
        assert!(c.next_upload(SERVER, 0).unwrap().is_some());
        assert!(c.next_upload(OTHER, 0).unwrap().is_none());
        assert_eq!(take_all(&mut c).len(), 2);

        c.save(Some(range(4, 6)), "log", SERVER, None).unwrap();
        c.move_uploads(SERVER, SERVER).unwrap();
        assert!(c.next_upload(SERVER, 0).unwrap().is_some());
        c.move_uploads(SERVER, OTHER).unwrap();
        assert!(c.next_upload(SERVER, 0).unwrap().is_none());
        assert!(c.next_upload(OTHER, 0).unwrap().is_some());
    }

    #[test]
    fn rows_without_a_server_are_read_again_or_shared_out() {
        const OWN: &str = "/home/tester/local-archive.db";
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        let log = dir.path().join("a.jsonl");
        fs::write(&log, "{}").unwrap();
        let log = log.to_str().unwrap();
        let at = |source_id: &str, path: &str| SourceCheckpoint {
            source_id: source_id.into(),
            path: path.into(),
            ..position(1)
        };
        c.save(Some(range(0, 2)), log, "", Some(&at("here", log)))
            .unwrap();
        let gone = at("gone", "/gone/b.jsonl");
        c.save(Some(range(3, 6)), "/gone/b.jsonl", "", Some(&gone))
            .unwrap();
        c.save(Some(range(6, 7)), "log", SERVER, None).unwrap();

        c.share_out_rows_without_server(SERVER, OWN, |s| s.session_uid == "ses_1")
            .unwrap();
        assert!(c.position("here").unwrap().is_none(), "it is read again");
        assert!(
            c.position("gone").unwrap().is_some(),
            "it can't be read again"
        );
        let sent: Vec<_> = take_all(&mut c).iter().flat_map(uids).collect();
        assert_eq!(sent, ["evt_6", "evt_4"]);
        let kept = c.next_upload(OWN, 0).unwrap().unwrap();
        let kept = decode(&kept.payload);
        assert_eq!(uids(&kept), ["evt_3", "evt_5"]);
        assert!(kept.sessions.iter().all(|s| s.session_uid != "ses_1"));
    }

    #[test]
    fn many_first_starts_at_once_all_get_the_queue() {
        for _ in 0..25 {
            let dir = tempdir().unwrap();
            std::thread::scope(|threads| {
                for _ in 0..8 {
                    threads.spawn(|| Queue::open(dir.path(), Limits::default()).unwrap());
                }
            });
        }
    }

    #[test]
    fn a_row_that_vanished_during_its_upload_counts_as_done() {
        let dir = tempdir().unwrap();
        let mut c = collector(dir.path());
        c.save(Some(range(0, 2)), "log", SERVER, None).unwrap();
        let u = c.next_upload(SERVER, 0).unwrap().unwrap();
        c.settle(&u, Answer::Accepted, 0).unwrap();
        let settled = c.settle(&u, refused("no"), 0).unwrap();
        assert_eq!(settled, Settled::Next);
    }

    fn old_queue(dir: &Path, files: &[(&str, bool, i64)]) {
        drop(collector(dir));
        fs::create_dir_all(dir.join("spool")).unwrap();
        let conn = Connection::open(dir.join("client.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE spool_queue (
                chunk_id TEXT PRIMARY KEY, batch_idempotency_key TEXT NOT NULL UNIQUE,
                file_name TEXT NOT NULL, compressed_bytes INTEGER NOT NULL,
                uncompressed_bytes INTEGER NOT NULL, event_count INTEGER NOT NULL,
                state TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                next_retry_at TEXT NOT NULL, last_error TEXT, created_at TEXT NOT NULL);",
        )
        .unwrap();
        for (i, (name, on_disk, size)) in files.iter().enumerate() {
            conn.execute(
                "INSERT INTO spool_queue VALUES (?1, ?1, ?1, 1, ?2, 5, 'quarantined', 0, '', NULL, '')",
                rusqlite::params![name, size],
            )
            .unwrap();
            if *on_disk {
                let json = serde_json::to_vec(&range(i * 5, i * 5 + 5)).unwrap();
                let file = zstd_compress(&json, 3).unwrap();
                fs::write(dir.join("spool").join(name), file).unwrap();
            }
        }
        conn.execute(
            "INSERT INTO source_checkpoints VALUES ('log','h','p',1,1,'',50,5,0,0,'',0,0,'')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn uploads_of_the_old_queue_are_taken_over() {
        let dir = tempdir().unwrap();
        old_queue(dir.path(), &[("a.zst", true, 100), ("b.zst", true, 100)]);
        assert_eq!(
            QueueStatus::read(dir.path(), SERVER)
                .unwrap()
                .waiting_events,
            10
        );
        let mut c = collector(dir.path());
        assert!(c.position("log").unwrap().is_some());
        c.claim_rows_without_server(SERVER).unwrap();
        assert_eq!(take_all(&mut c).len(), 2);
        assert!(!dir.path().join("spool").exists());
    }

    #[test]
    fn a_lost_or_oversized_file_of_the_old_queue_makes_every_log_be_read_again() {
        for bad in [("b.zst", false, 100), ("b.zst", true, 20 << 20)] {
            let dir = tempdir().unwrap();
            old_queue(dir.path(), &[("a.zst", true, 100), bad]);
            fs::write(dir.path().join("spool/mine.txt"), "keep").unwrap();
            let mut c = collector(dir.path());
            assert!(c.position("log").unwrap().is_none());
            c.claim_rows_without_server(SERVER).unwrap();
            assert_eq!(take_all(&mut c).len(), 1);
            assert!(dir.path().join("spool/mine.txt").exists());
            assert!(!dir.path().join("spool/b.zst").exists());
        }
    }

    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % sides
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Reply {
        TokenRejected,
        NoConnection,
        TryLater,
        TooLarge,
        Accepted,
    }

    #[derive(Clone, Copy, Debug)]
    struct Before {
        crash: bool,
        read_lines: Option<usize>,
    }

    #[derive(Clone, Copy, Debug)]
    struct Sent {
        reply: Reply,
        crash: bool,
    }

    trait Chance {
        const WAIT_MS: i64;
        fn before(&mut self, more_to_read: bool) -> Before;
        fn sent(&mut self) -> Sent;
    }

    impl Chance for Dice {
        const WAIT_MS: i64 = 1000;

        fn before(&mut self, more_to_read: bool) -> Before {
            let crash = self.roll(3) == 0;
            let reads = more_to_read && self.roll(2) == 0;
            Before {
                crash,
                read_lines: reads.then(|| 1 + usize::try_from(self.roll(20)).unwrap()),
            }
        }

        fn sent(&mut self) -> Sent {
            let reply = match self.roll(8) {
                0 => Reply::TokenRejected,
                1 => Reply::NoConnection,
                2 => Reply::TryLater,
                3 => Reply::TooLarge,
                _ => Reply::Accepted,
            };
            Sent {
                reply,
                crash: self.roll(5) == 0,
            }
        }
    }

    // why: when the lists end, everything goes well, so every case comes to an end
    struct Listed {
        before: std::vec::IntoIter<Before>,
        sent: std::vec::IntoIter<Sent>,
    }

    impl Chance for Listed {
        const WAIT_MS: i64 = 60_000;

        fn before(&mut self, _more_to_read: bool) -> Before {
            self.before.next().unwrap_or(Before {
                crash: false,
                read_lines: Some(20),
            })
        }

        fn sent(&mut self) -> Sent {
            self.sent.next().unwrap_or(Sent {
                reply: Reply::Accepted,
                crash: false,
            })
        }
    }

    #[test]
    fn a_crash_between_any_two_steps_loses_nothing() {
        std::thread::scope(|threads| {
            for first in 1..=12 {
                threads.spawn(move || {
                    for seed in (first..=60).step_by(12) {
                        let mut dice = Dice(u64::wrapping_mul(seed, 0x9E37_79B9_7F4A_7C15));
                        let poison = usize::try_from(dice.roll(60)).unwrap();
                        crash_at_random(&format!("seed {seed}"), 60, poison, &mut dice);
                    }
                });
            }
        });
    }

    fn config(cases: u32) -> ProptestConfig {
        let mut config = ProptestConfig::default();
        if std::env::var_os("PROPTEST_CASES").is_none() {
            config.cases = cases;
        }
        config.failure_persistence = Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        )));
        config
    }

    fn befores() -> impl Strategy<Value = Vec<Before>> {
        let read_lines = prop::option::of(1usize..=20);
        let before = (prop::bool::weighted(0.3), read_lines);
        vec(
            before.prop_map(|(crash, read_lines)| Before { crash, read_lines }),
            0..60,
        )
    }

    fn sents() -> impl Strategy<Value = Vec<Sent>> {
        let reply = prop_oneof![
            4 => Just(Reply::Accepted),
            1 => Just(Reply::TooLarge),
            1 => Just(Reply::TryLater),
            1 => Just(Reply::NoConnection),
            1 => Just(Reply::TokenRejected),
        ];
        let sent = (reply, prop::bool::weighted(0.2));
        vec(sent.prop_map(|(reply, crash)| Sent { reply, crash }), 0..40)
    }

    proptest! {
        #![proptest_config(config(24))]

        #[test]
        fn no_order_of_crashes_and_answers_loses_an_event(
            (total, poison) in (1usize..=60).prop_flat_map(|total| (Just(total), 0..total)),
            before in befores(),
            sent in sents(),
        ) {
            let mut listed = Listed { before: before.into_iter(), sent: sent.into_iter() };
            crash_at_random("this case", total, poison, &mut listed);
        }
    }

    fn crash_at_random<C: Chance>(case: &str, total: usize, poison: usize, chance: &mut C) {
        // why: only the program ends here, not the computer, so waiting for the disk tests nothing
        let dir = tempdir_in("/dev/shm").or_else(|_| tempdir()).unwrap();
        let poison = format!("evt_{poison}");
        let mut archive: BTreeMap<String, u32> = BTreeMap::new();
        let mut now = 0i64;
        let mut c = collector(dir.path());
        for step in 0.. {
            assert!(step < 5000, "{case} never finished");
            let lines = c
                .position("log")
                .unwrap()
                .map_or(0, |p| usize::try_from(p.line_num).unwrap());
            let before = chance.before(lines < total);
            if before.crash {
                drop(c);
                c = collector(dir.path());
            }
            if let Some(more) = before.read_lines.filter(|_| lines < total) {
                let to = (lines + more).min(total);
                c.save(Some(range(lines, to)), "log", SERVER, Some(&position(to)))
                    .unwrap();
                continue;
            }
            let Some(u) = c.next_upload(SERVER, now).unwrap() else {
                now += C::WAIT_MS;
                let st = QueueStatus::read(dir.path(), SERVER).unwrap();
                if lines == total && st.waiting_uploads == 0 {
                    break;
                }
                continue;
            };
            let b = decode(&u.payload);
            let sent = chance.sent();
            let answer = match sent.reply {
                Reply::TokenRejected => Answer::TokenRejected("401".into()),
                Reply::NoConnection => Answer::NoConnection("refused".into()),
                Reply::TryLater => Answer::TryLater {
                    reason: "500".into(),
                    after: None,
                },
                _ if uids(&b).contains(&poison) => refused("no"),
                Reply::TooLarge if b.events.len() > 1 => refused("413"),
                _ => {
                    for e in uids(&b) {
                        *archive.entry(e).or_default() += 1;
                    }
                    Answer::Accepted
                }
            };
            if sent.crash {
                drop(c);
                c = collector(dir.path());
                continue;
            }
            c.settle(&u, answer, now).unwrap();
        }
        assert_eq!(archive.len(), total - 1, "{case}");
        assert!(!archive.contains_key(&poison));
        let st = QueueStatus::read(dir.path(), SERVER).unwrap();
        assert_eq!(st.refused_events, 1, "{case}");
    }
}
