#![allow(clippy::unwrap_used)]

use serde_json::{Value, json};
use tapekeep_redact::{CustomRuleSpec, RedactionPolicy, Redactor};

fn redactor() -> Redactor {
    Redactor::compile(&RedactionPolicy::default(), [7u8; 32]).unwrap()
}

fn hidden(r: &Redactor, raw: &str) -> Value {
    let out = r.scrub_json_str(raw, false).unwrap().text;
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {raw} -> {out}"))
}

#[test]
fn a_header_line_hides_its_own_value_and_nothing_after_it() {
    let r = redactor();
    for name in ["Cookie", "Set-Cookie", "x-api-key", "X-Auth-Token"] {
        let value = "made-up-value-0001";
        let text = format!("GET /\r\n{name}: {value}\r\nHost: a.example");
        let out = hidden(
            &r,
            &json!({"a": text, "next": "kept", "z": [1, 2]}).to_string(),
        );
        assert_eq!(out["next"], "kept");
        assert_eq!(out["z"], json!([1, 2]));
        let shown = out["a"].as_str().unwrap();
        assert!(
            shown.starts_with(&format!("GET /\r\n{name}: [REDACTED:api_key_header:")),
            "{shown}"
        );
        assert!(shown.ends_with("]\r\nHost: a.example"), "{shown}");

        let short = json!({"a": format!("{name}: abc"), "next": "kept"});
        assert_eq!(hidden(&r, &short.to_string()), short);

        let as_a_name = json!({format!("{name}: {value}"): 1, "zz": "kept"}).to_string();
        let out = hidden(&r, &as_a_name);
        assert_eq!(out["zz"], "kept");
        assert!(!out.to_string().contains(value), "{out}");

        let quoted = json!({format!("{name}: a=\"{value}\"; b"): 1}).to_string();
        assert!(!hidden(&r, &quoted).to_string().contains(value));
    }
}

#[test]
fn a_number_that_is_hidden_leaves_valid_json() {
    let r = redactor();
    let raw = r#"{"card":4111111111111111,"parts":[0.4111111111111111,7],"next":"kept"}"#;
    let out = hidden(&r, raw);
    for number in [&out["card"], &out["parts"][0]] {
        let number = number.as_str().unwrap();
        assert!(number.contains("[REDACTED:credit_card:"), "{number}");
    }
    assert_eq!(out["parts"][1], 7);
    assert_eq!(out["next"], "kept");
    let found = r.scrub_json_str(raw, true).unwrap();
    assert_eq!(found.counts["credit_card"], 2);
    assert_eq!(found.hits.len(), 2);
}

#[test]
fn an_entry_that_a_rule_breaks_is_kept_as_text() {
    let r = redactor();
    // why: reading this number drops its last digits, so only the raw text looks like a card
    let out = hidden(&r, r#"{"n":0.4123456789012345008,"next":"kept"}"#);
    let text = out.as_str().unwrap();
    assert!(
        text.starts_with(r#"{"n":0.[REDACTED:credit_card:"#),
        "{text}"
    );
    assert!(text.ends_with(r#"],"next":"kept"}"#), "{text}");
    let policy = RedactionPolicy {
        custom_rules: vec![CustomRuleSpec {
            id: "badge".into(),
            pattern: r#""badge":([0-9]+)"#.into(),
            replace_group: Some(1),
        }],
        ..RedactionPolicy::default()
    };
    let r = Redactor::compile(&policy, [7u8; 32]).unwrap();
    let out = hidden(&r, r#"{"badge":31337,"next":"kept"}"#);
    let text = out.as_str().unwrap();
    assert!(
        text.starts_with(r#"{"badge":[REDACTED:custom_badge:"#),
        "{text}"
    );
    assert!(text.ends_with(r#"],"next":"kept"}"#), "{text}");
}

#[test]
fn a_header_and_its_value_in_two_strings_or_lines_are_hidden() {
    let r = redactor();
    let value = "zq=made-up-value-0001";
    for name in ["Cookie:", "set-cookie: ", "X-Api-Key:", "x-auth-token :"] {
        for (entry, kept) in [
            (json!([name, value, "next"]), json!([name, "?", "next"])),
            (
                json!(["-H", name, value, "https://a.example"]),
                json!(["-H", name, "?", "https://a.example"]),
            ),
            (json!([name, [value, 7]]), json!([name, ["?", 7]])),
            (json!([name, 1_234_567_890_u64]), json!([name, "?"])),
            (json!([name, "8 signs!"]), json!([name, "?"])),
            (
                json!([name, "7 signs", "https://a.example"]),
                json!([name, "7 signs", "https://a.example"]),
            ),
            (
                json!([format!("{name} theme=dark-1;"), value]),
                json!([format!("{name} ?"), "?"]),
            ),
            (
                json!({"name": name, "value": value, "on": true}),
                json!({"name": name, "value": "?", "on": true}),
            ),
            (
                json!({ name: value, "z": "https://a.example" }),
                json!({ name: "?", "z": "https://a.example" }),
            ),
            (
                json!({ name: {"a": [value, value]} }),
                json!({ name: {"a": ["?", "?"]} }),
            ),
            (
                json!({"text": format!("send me the {name}"), "id": "a-long-id-of-it"}),
                json!({"text": format!("send me the {name}"), "id": "a-long-id-of-it"}),
            ),
        ] {
            let found = r.scrub_json_str(&entry.to_string(), true).unwrap();
            let out: Value = serde_json::from_str(&found.text).unwrap();
            assert!(looks_like(&out, &kept), "{entry} -> {out}");
            assert_eq!(found.hits.len() as u64, found.counts.values().sum::<u64>());
            let quiet = r.scrub_json_str(&entry.to_string(), false).unwrap();
            assert!(quiet.hits.is_empty() && quiet.text == found.text);
            assert_eq!(
                r.scrub_json_str(&found.text, false).unwrap().text,
                found.text
            );

            for inner in [entry.to_string(), format!("{entry:#}")] {
                let once = json!({"out": inner, "z": "kept"}).to_string();
                let twice = json!({"out": once, "z": "kept"}).to_string();
                for raw in [once, twice] {
                    let out = hidden(&r, &raw);
                    assert_eq!(out["z"], "kept");
                    assert!(!out.to_string().contains("made-up-value"), "{raw} -> {out}");
                }
            }
        }
        for text in [
            format!("{name}\n  {value}"),
            format!("{name}\r\n{value}"),
            format!("{name}\n\"{value}\""),
            format!("{name} theme=dark-1;\r\n {value}"),
            format!("{name} theme=dark-1; \\\n {value}"),
        ] {
            let out = hidden(&r, &json!({"a": text, "z": "kept"}).to_string());
            assert_eq!(out["z"], "kept");
            assert!(
                !out.to_string().contains("made-up-value"),
                "{text:?} -> {out}"
            );
        }
        let lines = format!("{name} {value}\nHost: a.example\nthe rest stays");
        let out = hidden(&r, &json!([lines]).to_string());
        let shown = out[0].as_str().unwrap();
        assert!(
            shown.ends_with("]\nHost: a.example\nthe rest stays"),
            "{shown}"
        );
    }
    let many = json!({"Cookie:": vec![value; 70]}).to_string();
    let found = r.scrub_json_str(&many, true).unwrap();
    assert_eq!((found.counts["api_key_header"], found.hits.len()), (70, 64));
}

// why: a "?" stands for one hidden value, everything else has to be the same
fn looks_like(out: &Value, wanted: &Value) -> bool {
    match (out, wanted) {
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| looks_like(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|b| looks_like(v, b)))
        }
        (Value::String(a), Value::String(b)) if b.ends_with('?') => a
            .strip_prefix(&b[..b.len() - 1])
            .is_some_and(|a| a.starts_with("[REDACTED:api_key_header:") && a.ends_with(']')),
        (a, b) => a == b,
    }
}

#[test]
fn a_cut_cookie_goes_on_but_the_next_header_of_a_command_stays() {
    let r = redactor();
    let command = "curl https://a.example \\\n  -H 'Cookie: made-up-value-0001' \\\n  -H 'Accept: text/html' \\\n  --compressed";
    let cut =
        "curl -H 'Cookie: theme=dark-1; \\\n  made-up-value-0001' \\\n  -H 'Accept: text/html'";
    for text in [command, cut] {
        let shown = r.scrub_text(text, false).text;
        let out = hidden(&r, &json!([text]).to_string());
        assert_eq!(out[0].as_str().unwrap(), shown);
        assert!(!shown.contains("made-up-value"), "{shown}");
        assert!(shown.contains("-H 'Accept: text/html'"), "{shown}");
    }
}
