use proptest::prelude::*;
use serde_json::json;

use crate::parsers::{compact_preview, truncate_chars};

// why: these letters stand in no other part of the text, so a single one in a preview is a leak
const SECRET_LETTERS: &str = "FGHJLMNOPQSUVWXYZ";

fn letters(n: usize) -> impl Strategy<Value = String> {
    prop::string::string_regex(&format!("[{SECRET_LETTERS}]{{{n}}}")).unwrap()
}

fn secret() -> impl Strategy<Value = (&'static str, String)> {
    prop_oneof![
        (Just("anthropic"), letters(40)),
        (Just("github"), letters(36)),
        (Just("gitlab"), letters(20)),
        (Just("aws"), letters(16)),
        (Just("private key"), letters(90)),
    ]
}

// why: in pieces, so that no scanner takes this file or a saved case for a real key
fn write_out((kind, letters): &(&str, String)) -> String {
    match *kind {
        "anthropic" => ["sk-", "ant-", "api03-", letters].concat(),
        "github" => ["gh", "p_", letters].concat(),
        "gitlab" => ["gl", "pat-", letters].concat(),
        "aws" => ["AK", "IA", letters].concat(),
        _ => {
            let label = ["RSA PRIV", "ATE KEY"].concat();
            format!("-----BEGIN {label}-----\n{letters}\n-----END {label}-----")
        }
    }
}

fn around() -> impl Strategy<Value = String> {
    "([a-z0-9é .,:=\"'(){}\\[\\]\n-]{0,80}[ \n\"'(=])?"
}

fn check(whole: &str, preview: &str, max: usize) -> Result<(), TestCaseError> {
    if whole.chars().count() <= max {
        prop_assert_eq!(preview, whole);
        return Ok(());
    }
    let shown = preview.strip_suffix('…').unwrap_or(preview);
    prop_assert!(shown.chars().count() <= max, "{} is too long", preview);
    let label = ["RSA PRIV", "ATE KEY"].concat();
    let rest = shown.replace(&label, "");
    let leaked: String = rest
        .chars()
        .filter(|c| SECRET_LETTERS.contains(*c))
        .collect();
    prop_assert!(leaked.is_empty(), "{} shows {}", preview, leaked);
    Ok(())
}

proptest! {
    #[test]
    fn a_preview_keeps_to_its_limit(text in "\\PC{0,120}", max in 0usize..100) {
        let preview = truncate_chars(&text, max);
        if text.chars().count() <= max {
            prop_assert_eq!(&preview, &text);
        }
        let shown = preview.strip_suffix('…').unwrap_or(&preview);
        prop_assert!(shown.chars().count() <= max);
    }

    #[test]
    fn a_cut_preview_shows_no_letter_of_a_secret(
        before in around(),
        secret in secret(),
        after in around(),
        max in 0usize..240,
    ) {
        let after: String = after.chars().rev().collect();
        let text = format!("{before}{}{after}", write_out(&secret));
        check(&text, &truncate_chars(&text, max), max)?;
        check(&text, &compact_preview(&json!(text), max), max)?;
        let call = json!({"command": text, "timeout": 5});
        check(&call.to_string(), &compact_preview(&call, max), max)?;
    }
}
