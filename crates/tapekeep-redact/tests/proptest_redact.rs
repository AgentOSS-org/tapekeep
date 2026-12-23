use proptest::prelude::*;
use tapekeep_redact::{RedactionPolicy, Redactor};

fn test_redactor() -> Redactor {
    Redactor::compile(&RedactionPolicy::default(), [0x5a; 32])
        .unwrap_or_else(|err| panic!("default redactor compile failed: {err}"))
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn redactor_never_panics_and_is_idempotent(input in "\\PC{0,512}") {
        let redactor = test_redactor();
        let once = redactor.scrub_text(&input, true);
        let twice = redactor.scrub_text(&once.text, true);
        prop_assert_eq!(twice.text, once.text);
        prop_assert!(twice.hits.is_empty());
    }

    #[test]
    fn injected_api_secrets_never_survive(
        prefix in "[a-zA-Z0-9 _/:.-]{0,64}",
        body in "[A-Za-z0-9]{32,48}",
        suffix in "[a-zA-Z0-9 _/:.-]{0,64}",
    ) {
        let redactor = test_redactor();
        let anthropic = format!("sk-ant-api03-{body}");
        let github = format!("ghp_{body}");
        let sample = format!("{prefix} {anthropic} middle {github} {suffix}");
        let out = redactor.scrub_text(&sample, true);
        prop_assert!(!out.text.contains(&anthropic));
        prop_assert!(!out.text.contains(&github));
        prop_assert!(out.hits.len() >= 2);
    }

    #[test]
    fn bearer_headers_with_random_tokens_are_scrubbed(
        token in "[A-Za-z0-9._-]{24,64}",
    ) {
        let redactor = test_redactor();
        let line = format!("Authorization: Bearer {token}");
        let out = redactor.scrub_text(&line, true);
        prop_assert!(!out.text.contains(&token));
        prop_assert!(!out.hits.is_empty());
    }
}
