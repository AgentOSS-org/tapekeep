#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use serde_json::json;
use tapekeep_redact::{
    CustomRuleSpec, REDACTOR_VERSION, RedactError, RedactionPolicy, Redactor, TraceIgnore,
    derive_compact_title, hide_canaries, is_start_of_secret, load_or_create_placeholder_key,
    server_canary_scan,
};
use tapekeep_schema::{BatchEnvelope, EventRecord};

fn redactor() -> Redactor {
    Redactor::compile(&RedactionPolicy::default(), [7u8; 32]).unwrap()
}

fn with_rule(
    id: &str,
    pattern: &str,
    replace_group: Option<usize>,
) -> Result<Redactor, RedactError> {
    let policy = RedactionPolicy {
        custom_rules: vec![CustomRuleSpec {
            id: id.into(),
            pattern: pattern.into(),
            replace_group,
        }],
        ..RedactionPolicy::default()
    };
    Redactor::compile(&policy, [7u8; 32])
}

fn anthropic(n: usize) -> String {
    format!("sk-ant-{}{n:04}{}", "api03-", "aB3dE5gH".repeat(3))
}

fn event(uid: &str, session: &str, kind: &str, text: &str, raw: &str) -> EventRecord {
    serde_json::from_value(json!({
        "event_uid": uid, "session_uid": session, "seq_num": 1, "event_kind": kind,
        "occurred_at": "2026-12-22T20:00:00Z", "text_body": text, "files_touched": [],
        "redaction_count": 0, "raw_verbatim_json": raw,
    }))
    .unwrap()
}

fn batch(sessions: &[(&str, Option<&str>)], events: Vec<EventRecord>) -> BatchEnvelope {
    let sessions: Vec<_> = sessions
        .iter()
        .map(|(uid, title)| {
            json!({"session_uid": uid, "harness": "codex", "external_session_id": uid,
                "title": title, "started_at": "2026-12-22T20:00:00Z"})
        })
        .collect();
    let mut batch: BatchEnvelope = serde_json::from_value(json!({
        "schema_version": 1, "client_id": "c", "host_label": "h", "events": [],
        "sessions": sessions,
        "redaction_proof": {"checked": false, "redactor_version": "", "ruleset_sha256": "",
            "counts": {}},
    }))
    .unwrap();
    batch.events = events;
    batch
}

#[test]
fn a_policy_file_changes_what_it_names_and_nothing_else() {
    let read = |src: &str| RedactionPolicy::from_toml_str(src).unwrap();
    let hides = |policy: &RedactionPolicy, text: &str| {
        let r = Redactor::compile(policy, [7u8; 32]).unwrap();
        r.scrub_text(text, false).text != text
    };
    let mail = "write to bob@mail.example";
    let ssn = ["123", "45", "6789"].join("-");
    let random = concat!("secret: ", "aB3dE5gH7jK9mN1pQ2rS4tU6vW8xY0zC");
    let empty = read("");
    assert!(hides(&empty, &ssn) && hides(&empty, random) && !hides(&empty, mail));
    let all = read("scrub_emails = true");
    assert!(hides(&all, mail) && hides(&all, &ssn));
    let no_numbers = read("enable_pii = false\nscrub_emails = true");
    assert!(!hides(&no_numbers, &ssn) && !hides(&no_numbers, mail));
    assert!(!hides(&read("enable_entropy_context = false"), random));
    let own = read("[[custom_rules]]\nid = \"badge\"\npattern = \"badge-[0-9]+\"");
    assert!(hides(&own, "badge-31337") && !hides(&empty, "badge-31337"));
    for broken in [
        "enable_pii = ",
        "enable_pii = 3",
        "[[custom_rules]]\nid = \"x\"",
        "[[custom_rule]]\nid = \"x\"\npattern = \"x\"",
        "[[custom_rules]]\nid = \"x\"\npattern = \"x\"\nreplace_grup = 1",
        "scrub_email = true",
    ] {
        let err = RedactionPolicy::from_toml_str(broken).unwrap_err();
        assert!(matches!(err, RedactError::PolicyParse(_)), "{err}");
    }
}

#[test]
fn a_rule_of_your_own_needs_a_plain_name_and_a_group_that_exists() {
    for id in ["badge", "my-rule_1", "_", "-", "7"] {
        let r = with_rule(id, "badge-([0-9]+)", Some(1)).unwrap();
        let out = r.scrub_text("badge-31337.", false).text;
        assert!(
            out.starts_with(&format!("badge-[REDACTED:custom_{id}:")),
            "{out}"
        );
    }
    for id in ["", " ", "a b", "a.b", "a:b", "a]", "ä"] {
        let err = with_rule(id, "x", None).err().unwrap();
        assert!(err.to_string().contains("non-empty"), "{id:?}: {err}");
    }
    for pattern in ["", "  "] {
        let err = with_rule("badge", pattern, None).err().unwrap();
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }
    let err = with_rule("badge", "badge-([0-9]+)", Some(2)).err().unwrap();
    assert!(err.to_string().contains("out of range"), "{err}");
}

#[test]
fn a_rule_of_your_own_may_be_large_but_not_without_limit() {
    let hides = |r: &Redactor, text: &str| r.scrub_text(text, false).text != text;
    let r = with_rule("large", r"x\w{160}", None).unwrap();
    assert!(hides(&r, &format!("x{}", "ä".repeat(160))));
    let err = with_rule("huge", r"(?:\w{100}){100}", None).err().unwrap();
    assert!(matches!(err, RedactError::RuleCompile { .. }), "{err}");
}

#[test]
fn a_rule_of_your_own_also_hides_what_stands_in_a_picture() {
    let r = with_rule("own", "AIza[A-Za-z0-9]{35}", None).unwrap();
    let filler = "aB3+dE5/gH7jK9mN1pQ2rS4tU6vW8xY0zC".repeat(20);
    let key = ["AI", "za", &"aB3dE5gH".repeat(5)[..35]].concat();
    let text = format!("{filler}/{key}/{filler}");
    assert_eq!(redactor().scrub_text(&text, false).text, text);
    let out = r.scrub_text(&text, false).text;
    assert!(!out.contains(&key) && out.contains("[REDACTED:custom_own:"));
}

#[test]
fn a_placeholder_is_never_hidden_a_second_time() {
    for id in ["password", "api_key", "database_url", "auth_token", "x"] {
        let r = with_rule(id, "badge-[0-9]+", None).unwrap();
        for text in [
            "badge-31337",
            "a badge-31337 b",
            "{\"a\":\"badge-31337\"}",
            "\"badge-31337\"",
        ] {
            let once = r.scrub_text(text, false).text;
            assert!(once.contains(&format!("[REDACTED:custom_{id}:")), "{once}");
            assert_eq!(r.scrub_text(&once, false).text, once);
            assert_eq!(r.scrub_json_str(&once, false).unwrap().text, once);
        }
    }
}

#[test]
fn the_fingerprint_of_the_rules_changes_with_the_rules_only() {
    let plain = redactor();
    let sha = plain.ruleset_sha256();
    assert_eq!(sha.len(), 64);
    assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));
    let other_key = Redactor::compile(&RedactionPolicy::default(), [8u8; 32]).unwrap();
    assert_eq!(other_key.ruleset_sha256(), sha);
    let own = with_rule("badge", "badge-[0-9]+", None).unwrap();
    assert_ne!(own.ruleset_sha256(), sha);
    let shown = format!("{plain:?}");
    assert!(
        shown.contains(sha) && shown.contains("rule_count"),
        "{shown}"
    );
    assert!(
        !shown.contains("placeholder_key") && !shown.contains("7, 7"),
        "{shown}"
    );
}

#[test]
fn every_hidden_secret_is_counted_and_the_first_64_are_listed() {
    let r = redactor();
    let many = |n: usize| (0..n).map(anthropic).collect::<Vec<_>>();
    // why: this one is found in the raw text only, because the name and the secret are two strings
    let named = |n: usize| {
        let all = (0..n).map(|i| format!("{{\"password\":\"made-up-{i:04}\"}}"));
        format!("[{}]", all.collect::<Vec<_>>().join(","))
    };
    let web_keys = |n: usize| {
        let all = (0..n).map(|i| json!({"d": format!("made-up-value-made-up-{i:04}")}));
        json!(all.collect::<Vec<_>>()).to_string()
    };
    for (secrets, listed) in [(0, 0), (3, 3), (64, 64), (70, 64)] {
        for raw in [
            json!(many(secrets)).to_string(),
            json!(vec![4_111_111_111_111_111_u64; secrets]).to_string(),
            named(secrets),
            web_keys(secrets),
        ] {
            let found = r.scrub_json_str(&raw, true).unwrap();
            let counted: u64 = found.counts.values().sum();
            assert_eq!(
                (counted, found.hits.len()),
                (secrets as u64, listed),
                "{raw:.60}"
            );
            assert!(r.scrub_json_str(&raw, false).unwrap().hits.is_empty());
        }
        let text = many(secrets).join(" ");
        let found = r.scrub_text(&text, true);
        let counted: u64 = found.counts.values().sum();
        assert_eq!((counted, found.hits.len()), (secrets as u64, listed));
        assert!(r.scrub_text(&text, false).hits.is_empty());
    }
}

#[test]
fn the_list_stays_at_64_when_only_the_raw_text_shows_the_last_secret() {
    let keys: Vec<_> = (0..64).map(anthropic).collect();
    let raw = json!({"a": keys, "password": "made-up-value"}).to_string();
    let found = redactor().scrub_json_str(&raw, true).unwrap();
    assert_eq!(found.counts.values().sum::<u64>(), 65);
    assert_eq!(found.hits.len(), 64);
    assert!(!found.text.contains("made-up-value"));
}

#[test]
fn a_batch_lists_the_first_128_secrets_and_those_in_titles() {
    let r = redactor();
    let text = |from: usize, n: usize| {
        (from..from + n)
            .map(anthropic)
            .collect::<Vec<_>>()
            .join(" ")
    };
    for (in_events, in_title) in [(1, 2), (42, 1), (42, 2), (42, 3), (43, 0), (43, 1), (60, 3)] {
        let events = (0..3).map(|i| {
            event(
                &format!("e{i}"),
                "s",
                "assistant_msg",
                &text(i * 100, in_events),
                "{}",
            )
        });
        let title = text(900, in_title);
        let mut batch = batch(&[("s", Some(&title))], events.collect());
        let hits = r.scrub_batch(&mut batch, true).unwrap();
        assert_eq!(
            hits.len(),
            128.min(in_events * 3 + in_title),
            "{in_events}, {in_title}"
        );
        let counted: u64 = batch.redaction_proof.counts.values().sum();
        assert_eq!(counted, (in_events * 3 + in_title) as u64);
        assert!(
            !batch.sessions[0]
                .title
                .as_deref()
                .unwrap_or("")
                .contains("aB3dE5gH")
        );
        assert!(batch.redaction_proof.checked);
        assert_eq!(batch.redaction_proof.redactor_version, REDACTOR_VERSION);
        assert_eq!(batch.redaction_proof.ruleset_sha256, r.ruleset_sha256());
        assert!(r.scrub_batch(&mut batch, false).unwrap().is_empty());
    }
}

#[test]
fn a_listed_secret_shows_six_letters_at_most() {
    let r = with_rule("own", "badge-[0-9a-zü]+", None).unwrap();
    for (secret, shown) in [
        ("badge-1", "••••"),
        ("badge-1234", "••••"),
        ("badge-1üüü", "••••"),
        ("badge-12345", "badge-••••"),
        ("badge-12345678901234567890", "badge-••••"),
    ] {
        let hits = r.scrub_text(secret, true).hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].preview_before, shown, "{secret}");
        assert_eq!(hits[0].rule_id, "custom_own");
        assert_eq!(hits[0].placeholder, r.placeholder("custom_own", secret));
    }
}

#[test]
fn a_secret_written_with_escapes_is_found_in_every_part_of_an_entry() {
    let r = redactor();
    let key = anthropic(1);
    let escaped: String = key.bytes().map(|b| format!("\\u{b:04x}")).collect();
    for shape in [
        "\"{}\"",
        "{\"a\":\"{}\"}",
        "[\"{}\"]",
        "{\"a\":[1,[\"{}\"]]}",
        "{\"a\":{\"b\":[{\"c\":\"x {} y\"}]}}",
    ] {
        let found = r
            .scrub_json_str(&shape.replace("{}", &escaped), true)
            .unwrap();
        assert!(
            found.text.contains("[REDACTED:anthropic_key:"),
            "{}",
            found.text
        );
        assert!(!found.text.contains(&escaped[60..]) && !found.text.contains(&key[10..]));
        assert_eq!(
            found.counts,
            BTreeMap::from([("anthropic_key".to_owned(), 1)])
        );
        assert_eq!(found.hits.len(), 1);
    }
    let untouched = "{ \"a\" : [ \"\\u0061\", 1.50, null ] }";
    assert_eq!(r.scrub_json_str(untouched, true).unwrap().text, untouched);
}

#[test]
fn a_chat_without_a_title_gets_its_first_prompt() {
    let r = redactor();
    let events = vec![
        event("e1", "s1", "assistant_msg", "an answer", "{}"),
        event("e2", "s1", "user_msg", " \n ", "{}"),
        event("e3", "s1", "user_msg", "the first\n question", "{}"),
        event("e4", "s1", "user_msg", "the second question", "{}"),
        event("e5", "s2", "tool_result", "a result", "{}"),
    ];
    let mut batch = batch(
        &[("s1", None), ("s2", None), ("s3", Some(" its  own "))],
        events,
    );
    r.scrub_batch(&mut batch, false).unwrap();
    let titles: Vec<_> = batch.sessions.iter().map(|s| s.title.as_deref()).collect();
    assert_eq!(titles, [Some("the first question"), None, Some("its own")]);
}

#[test]
fn a_title_is_cut_only_when_it_is_longer_than_96_characters() {
    for (long, shown) in [(1, 1), (95, 95), (96, 96), (97, 96), (300, 96)] {
        let title = derive_compact_title(&"ü".repeat(long));
        let cut = title.strip_suffix('…');
        assert_eq!(cut.is_some(), long > 96, "{long}");
        assert_eq!(cut.unwrap_or(&title), "ü".repeat(shown));
    }
}

#[test]
fn the_server_knows_a_private_key_by_its_first_line() {
    let line = |label: &str| format!("text\n-----BEGIN {label}-----\nMIIE");
    for label in [
        "PRIVATE KEY",
        "RSA PRIVATE KEY",
        "ENCRYPTED PRIVATE KEY",
        "SSH2 ENCRYPTED PRIVATE KEY",
        "ED25519 PRIVATE KEY",
        "PGP PRIVATE KEY BLOCK",
    ] {
        assert_eq!(
            server_canary_scan(&line(label)),
            Some("raw_pem_private_key"),
            "{label}"
        );
        let after_another = line("CERTIFICATE") + &line(label);
        assert_eq!(
            server_canary_scan(&after_another),
            Some("raw_pem_private_key")
        );
        assert!(server_canary_scan(&redactor().scrub_text(&line(label), false).text).is_none());
    }
    for label in [
        "PUBLIC KEY",
        "CERTIFICATE",
        "my PRIVATE KEY",
        "{x} PRIVATE KEY",
        "PRIVATE KEY x",
    ] {
        assert_eq!(server_canary_scan(&line(label)), None, "{label}");
    }
    assert_eq!(server_canary_scan("-----BEGIN PRIVATE KEY"), None);
    for (start, kind) in [
        ("sk-ant-api", "raw_anthropic_key"),
        ("sk-ant-admin", "raw_anthropic_key"),
        ("github_pat_", "raw_github_pat"),
    ] {
        assert_eq!(server_canary_scan(&format!("x {start}")), Some(kind));
        assert_eq!(server_canary_scan(&start[..start.len() - 1]), None);
    }
}

#[test]
fn the_server_counts_what_it_hid_in_texts_and_titles() {
    let secret = format!("key {}", anthropic(1));
    let mut events = vec![
        event(
            "e1",
            "s1",
            "tool_result",
            &secret,
            &json!({ "out": secret }).to_string(),
        ),
        event("e2", "s1", "tool_result", "nothing", "{}"),
        event("e3", "s1", "tool_result", "nothing", "{}"),
    ];
    events[0].redaction_count = 5;
    events[2].files_touched =
        serde_json::from_value(json!([{"path_rel": format!("a/{}", anthropic(2)), "op": "write"}]))
            .unwrap();
    let sessions = [
        ("s1", Some(secret.as_str())),
        ("s2", Some("fine")),
        ("s3", Some(&secret)),
    ];
    let batch = batch(&sessions, events);
    let (clean, hidden) = hide_canaries(&batch).unwrap().unwrap();
    assert_eq!(hidden, 4);
    let counts: Vec<_> = clean.events.iter().map(|e| e.redaction_count).collect();
    assert_eq!(counts, [7, 0, 1]);
    for at in [0, 2] {
        let title = clean.sessions[at].title.as_deref().unwrap();
        assert!(title.starts_with("key [REDACTED:anthropic_key:"), "{title}");
    }
    assert_eq!(clean.sessions[1], batch.sessions[1]);
    assert_eq!(clean.events[1], batch.events[1]);
    assert!(hide_canaries(&clean).unwrap().is_none());

    let mut only_title = batch;
    only_title.events.clear();
    assert_eq!(hide_canaries(&only_title).unwrap().unwrap().1, 2);
}

#[test]
fn the_start_of_a_private_key_is_told_from_other_lines() {
    for tail in [
        "-----BEGIN ",
        "-----BEGIN RSA PRIV",
        "-----BEGIN SSH2 ENCRYPTED PRIVATE KEY",
        "-----BEGIN PRIVATE KEY--",
        concat!("-----BEGIN ", "PGP PRIVATE KEY BLOCK-----"),
    ] {
        assert!(is_start_of_secret("text ", tail), "{tail}");
    }
    for tail in [
        "-----BEGIN rsa",
        "-----BEGIN RSA_KEY",
        concat!("-----BEGIN ", "RSA PRIVATE KEY-----\nMIIE"),
    ] {
        assert!(!is_start_of_secret("text ", tail), "{tail}");
    }
}

#[test]
fn a_half_secret_is_judged_by_what_it_grows_into() {
    for (before, tail, wanted) in [
        ("DB_PASSWORD=", "hunt", true),
        // why: the secret begins before the cut or stands elsewhere, so this text is no start of one
        ("DB_PASSWORD=hunter2", "hunter2", false),
        ("DB_PASSWORD=hunter2hunter2 and ", "then", false),
        ("DB_PASSWORD=", "hunter2,", true),
        ("DB_PASSWORD=\"", "my long pa", true),
        ("DB_PASSWORD=", "hunter2, then", false),
        ("DB_PASSWORD=\"hunter2\" and ", "then", false),
    ] {
        assert_eq!(is_start_of_secret(before, tail), wanted, "{before}|{tail}");
    }
    // why: the text before is cut to its last bytes, and that must not split a letter
    for letters in 505..520 {
        for sign in ["ü", "→", "🔥"] {
            let before = format!("{sign}{} PASSWORD=", "x".repeat(letters - 10));
            assert!(is_start_of_secret(&before, "hunt"));
            let before = format!("{} PASSWORD=", sign.repeat(letters));
            assert!(is_start_of_secret(&before, "hunt"));
            let before = format!("{}{}\\n", sign.repeat(letters), "x".repeat(letters % 4));
            assert!(is_start_of_secret(&before, "ghp_"));
        }
    }
}

#[test]
fn a_key_file_that_cannot_be_read_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let err = load_or_create_placeholder_key(dir.path())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&format!("read {}", dir.path().display())),
        "{err}"
    );
}

#[cfg(unix)]
#[test]
fn a_key_file_that_may_only_be_read_still_works() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("placeholder.key");
    let key = load_or_create_placeholder_key(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
    assert_eq!(load_or_create_placeholder_key(&path).unwrap(), key);
}

#[test]
fn ignore_rules_are_counted_without_comments() {
    assert_eq!(TraceIgnore::empty().pattern_count(), 0);
    let rules = TraceIgnore::from_lines("# a comment\nsecret\n\n!open\n/a/b\n*.env # why\n");
    assert_eq!(rules.unwrap().pattern_count(), 3);
}

#[test]
fn an_accent_matches_however_it_is_written() {
    let (one, two) = ("caf\u{e9}", "cafe\u{301}");
    for rule in [one, two] {
        let rules = TraceIgnore::from_lines(rule).unwrap();
        for folder in [one, two] {
            assert!(rules.is_ignored(&format!("a/{folder}/b")), "{rule:?}");
        }
        assert!(!rules.is_ignored("a/cafe/b"));
    }
}

#[cfg(unix)]
#[test]
fn a_backslash_is_a_letter_in_a_folder_name_on_unix() {
    let rules = TraceIgnore::from_lines("secret").unwrap();
    assert!(!rules.is_ignored("a\\secret"));
    assert!(rules.is_ignored("a/secret"));
}
