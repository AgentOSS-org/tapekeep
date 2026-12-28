use std::sync::LazyLock;

use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use serde_json::Value;
use tapekeep_redact::{RedactionPolicy, Redactor};

// why: compiling the rules takes far longer than using them, and doing it for every case took 20 seconds
static REDACTOR: LazyLock<Redactor> = LazyLock::new(|| {
    Redactor::compile(&RedactionPolicy::default(), [0x5a; 32])
        .unwrap_or_else(|err| panic!("default redactor compile failed: {err}"))
});

fn config() -> ProptestConfig {
    let by_hand = std::env::var_os("PROPTEST_CASES").is_some();
    let default = ProptestConfig::default();
    ProptestConfig {
        cases: if by_hand { default.cases } else { 128 },
        // why: a case that failed once is tried again on every later run, so commit this file. All its data is made up
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("regressions"))),
        ..default
    }
}

// why: pieces that rules look for, put together at random, reach the places where a rule meets a quote or a bracket
fn text() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        3 => "\\PC{0,12}",
        2 => "[a-zA-Z0-9+/_-]{1,48}",
        1 => "[0-9]{12,20}",
        4 => prop::sample::select(vec![
            "cookie: ", "x-api-key:", "password=", "password:", "\"api_key\": \"", "TOKEN=",
            "Authorization: Bearer ", "https://bob:", "@host/", "curl -u bob:", "mysql -p",
            "sk-ant-api03-", "ghp_", "npm_", "eyJ", "4111 1111 1111 1111", "123-45-6789",
            "\n", "\r\n", "\t", "\\", "\\n", "\"", "'", "\u{1b}[1m", "%22", "[REDACTED:", "]", "ü", "🔥",
        ])
        .prop_map(str::to_owned),
    ];
    prop::collection::vec(piece, 0..6).prop_map(|pieces| pieces.concat())
}

fn json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<f64>().prop_map(Value::from),
        (0.0..1.0).prop_map(Value::from),
        (4_000_000_000_000_000_u64..5_600_000_000_000_000).prop_map(Value::from),
        text().prop_map(Value::from),
    ];
    leaf.prop_recursive(4, 32, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::from),
            prop::collection::vec((text(), inner), 0..6)
                .prop_map(|fields| Value::Object(fields.into_iter().collect())),
        ]
    })
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn whatever_stands_in_quotes_after_the_name_of_a_secret_is_hidden(
        value in r"[ -\[\]-~é→]{8,60}",
        quote in prop::sample::select(vec!['"', '\'']),
        is_in_json in any::<bool>(),
    ) {
        let value = value.replace(quote, "_");
        prop_assume!(value.trim().chars().count() >= 8);
        prop_assume!(!value.trim().starts_with(['$', '`', '{']));
        let line = format!("export DB_PASSWORD={quote}{value}{quote} && ./run");
        let hidden = |text: &str| {
            text.starts_with(&format!("export DB_PASSWORD={quote}[REDACTED:env_secret:"))
                && text.ends_with(&format!("]{quote} && ./run"))
        };
        let out = if is_in_json {
            let json = serde_json::json!({ "output": line }).to_string();
            let out = REDACTOR.scrub_json_str(&json, false).unwrap().text;
            let out: serde_json::Value = serde_json::from_str(&out).unwrap();
            out["output"].as_str().unwrap().to_owned()
        } else {
            REDACTOR.scrub_text(&line, false).text
        };
        prop_assert!(hidden(&out), "{line} -> {out}");
    }

    #[test]
    fn valid_json_stays_valid(value in json(), indented in any::<bool>()) {
        let raw = if indented { format!("{value:#}") } else { value.to_string() };
        let out = REDACTOR.scrub_json_str(&raw, false).unwrap().text;
        prop_assert!(serde_json::from_str::<Value>(&out).is_ok(), "{} -> {}", raw, out);
    }

    #[test]
    fn redactor_never_panics_and_is_idempotent(input in "\\PC{0,512}") {
        let once = REDACTOR.scrub_text(&input, true);
        let twice = REDACTOR.scrub_text(&once.text, true);
        prop_assert_eq!(twice.text, once.text);
        prop_assert!(twice.hits.is_empty());
    }

    #[test]
    fn injected_api_secrets_never_survive(
        prefix in "[a-zA-Z0-9 _/:.-]{0,64}",
        body in "[A-Za-z0-9]{32,48}",
        suffix in "[a-zA-Z0-9 _/:.-]{0,64}",
    ) {
        let anthropic = format!("sk-ant-api03-{body}");
        let github = format!("ghp_{body}");
        let sample = format!("{prefix} {anthropic} middle {github} {suffix}");
        let out = REDACTOR.scrub_text(&sample, true);
        prop_assert!(!out.text.contains(&anthropic));
        prop_assert!(!out.text.contains(&github));
        prop_assert!(out.hits.len() >= 2);
    }

    #[test]
    fn bearer_headers_with_random_tokens_are_scrubbed(
        token in "[A-Za-z0-9._-]{24,64}",
    ) {
        let line = format!("Authorization: Bearer {token}");
        let out = REDACTOR.scrub_text(&line, true);
        prop_assert!(!out.text.contains(&token));
        prop_assert!(!out.hits.is_empty());
    }
}
