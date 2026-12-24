#![allow(clippy::unwrap_used)]

use std::sync::LazyLock;

use tapekeep_redact::{RedactionPolicy, Redactor};

static REDACTOR: LazyLock<Redactor> =
    LazyLock::new(|| Redactor::compile(&RedactionPolicy::default(), [7u8; 32]).unwrap());

// why: too plain for the rules that look for random letters, so only the rule under test can hide it
const PLAIN: &str = "made-up-value-0001";
const RANDOM: &str = "aB3dE5gH7jK9mN1pQ2rS4tU6vW8xY0zC";

// why: written out here a second time, so that a name lost from the rules is noticed
const NAMES: [&str; 28] = [
    "api_key",
    "api-key",
    "apikey",
    "secret_key",
    "secretkey",
    "access_key",
    "private_key",
    "client_secret",
    "clientsecret",
    "webhook_secret",
    "jwt_secret",
    "app_secret",
    "signing_key",
    "auth_token",
    "access_token",
    "refresh_token",
    "bearer_token",
    "bearer_token_bedrock",
    "session_token",
    "sessiontoken",
    "password",
    "passwd",
    "passphrase",
    "database_url",
    "postgres_url",
    "redis_url",
    "dsn",
    "my_password",
];

fn assert_hidden(shape: &str, value: &str) {
    let text = shape.replace("{}", value);
    let out = REDACTOR.scrub_text(&text, false).text;
    let raw = serde_json::json!({ "out": text }).to_string();
    let json = REDACTOR.scrub_json_str(&raw, false).unwrap().text;
    for out in [out, json] {
        // why: the first half can be gone while the rest of the secret is still there
        let parts = [value, &value[..value.len() / 2], &value[value.len() / 2..]];
        assert!(
            !parts.iter().any(|part| out.contains(part)),
            "{shape} -> {out}"
        );
        assert!(out.contains("[REDACTED:"), "{shape} -> {out}");
    }
}

#[test]
fn every_name_of_a_secret_is_known_in_every_way_to_write_it() {
    for name in NAMES {
        let capitals = name.to_ascii_uppercase();
        for shape in [
            format!("{name}={{}}"),
            format!("{name}: {{}}"),
            format!("{name} = \"{{}}\""),
            format!("{capitals}={{}}"),
            format!("{{\"{name}\":\"{{}}\"}}"),
            format!("{{\"{capitals}\": \"{{}}\"}}"),
            format!("{{'{name}': '{{}}'}}"),
            format!("{{'{capitals}':'{{}}'}}"),
        ] {
            assert_hidden(&shape, PLAIN);
        }
        // why: a dash cannot stand in the name of a variable
        if !name.contains('-') {
            for shape in [
                format!("os.environ[\"{capitals}\"] = \"{{}}\""),
                format!("os.environ['{name}']='{{}}'"),
                format!("set -gx {capitals} {{}}"),
                format!("setx {name} {{}}"),
                format!("setx /M {capitals} \"{{}}\""),
            ] {
                assert_hidden(&shape, PLAIN);
            }
        }
    }
    for shape in [
        "MY_TOKEN={}",
        "MY_SECRET={}",
        "a\\nMY_TOKEN={}",
        "a\\tMY_SECRET='{}'",
        "os.environ['MY_TOKEN'] = '{}'",
        "os.environ['MY_SECRET'] = '{}'",
        "set -x MY_SECRET {}",
        "a\\nset -x MY_TOKEN {}",
    ] {
        assert_hidden(shape, PLAIN);
    }
}

#[test]
fn an_escaped_sign_does_not_end_a_named_secret() {
    for shape in [r#"{"password": "{}"}"#, "{'password': '{}'}"] {
        for value in [r"a\nb\tc\\de-0001", r"\\\\\\\\\\\\\\\\"] {
            let text = shape.replace("{}", value);
            let out = REDACTOR.scrub_text(&text, false).text;
            assert!(!out.contains(&value[4..]), "{text} -> {out}");
        }
    }
}

#[test]
fn a_random_value_is_hidden_after_every_general_name() {
    for shape in [
        "secret: {}",
        "token = {}",
        "key={}",
        "\"credential\": \"{}\"",
        "bearer={}",
        "passwd: '{}'",
        "MY_SECRET: {}",
        "MY_TOKEN: '{}'",
        "a\\nMY_SECRET: {}",
    ] {
        assert_hidden(shape, RANDOM);
    }
}

#[test]
fn every_header_with_a_secret_is_hidden() {
    for name in [
        "Cookie",
        "cookie",
        "Set-Cookie",
        "X-Api-Key",
        "x-api-key",
        "x-auth-token",
    ] {
        for before in ["", "-H '", "< ", "a\\n", "a\\r", "a\\t"] {
            assert_hidden(&format!("{before}{name}: {{}}"), PLAIN);
        }
    }
    for kind in ["Bearer", "bearer", "Basic", "basic", "Token", "token"] {
        for before in ["", "-H '", "a\\n", "a\\r", "a\\t"] {
            for name in ["Authorization: ", "authorization=", "\"Authorization\": \""] {
                assert_hidden(&format!("{before}{name}{kind} {{}}"), PLAIN);
            }
        }
    }
    for shape in ["use Bearer {}", "BEARER {}", "a\\nbearer\t{}", "Bearer {}"] {
        assert_hidden(shape, "made-up-value-0001-long");
    }
}

#[test]
fn every_option_with_a_secret_is_hidden() {
    for shape in [
        "tool --api-key {}",
        "tool --apikey={}",
        "tool --api-key \\\n  {}",
        "[\"tool\",\"--api-key\",\"{}\"]",
        "cline auth -p x -k {}",
        "api-key:\n  - name={}",
        "tool --client-secret {}",
        "tool --client-secret={}",
        "tool --client-secret \\\n  {}",
        "[\"tool\",\"--client-secret\",\"{}\"]",
        concat!("curl -", "u bob:{} https://a.example"),
        concat!("curl -s --", "user bob:{} https://a.example"),
        concat!("curl --", "user=\"bob:{}\""),
        "mysql -u root -p{}",
        "mysqldump -u root -p{} db",
        "mysqladmin -p{} status",
        "mariadb -h a -p{}",
    ] {
        assert_hidden(shape, PLAIN);
    }
}

#[test]
fn every_private_part_of_a_web_key_is_hidden() {
    for part in ["d", "p", "q", "dp", "dq", "qi", "k"] {
        assert_hidden(&format!("{{\"kty\":\"RSA\",\"{part}\":\"{{}}\"}}"), PLAIN);
        assert_hidden(&format!("{{'kty': 'RSA', '{part}': '{{}}'}}"), PLAIN);
    }
    for part in ["n", "e", "x"] {
        let text = format!("{{\"kty\":\"RSA\",\"{part}\":\"{PLAIN}\"}}");
        assert_eq!(REDACTOR.scrub_text(&text, false).text, text);
    }
}

#[test]
fn numbers_of_people_and_cards_are_hidden_also_alone() {
    let ssn = ["123", "45", "6789"].join("-");
    for shape in ["{}", "my number is {}.", "{\"ssn\":\"{}\"}"] {
        assert_hidden(shape, &ssn);
    }
    for number in [
        "4222222222222",
        "4111111111111111",
        "4111 1111 1111 1111",
        "5500-0055-5555-5559",
        "5555555555554444",
        "2223003122003222",
        "378282246310005",
        "341111111111111",
        "6011111111111117",
        "30569309025904",
        "3530111333300000",
        "6200000000000005",
    ] {
        assert_hidden("{}", number);
        assert_hidden("paid with {}, thanks", number);
        // why: with one digit changed it is no card number any more
        let last = if number.ends_with('1') { "2" } else { "1" };
        let wrong = [&number[..number.len() - 1], last].concat();
        assert_eq!(REDACTOR.scrub_text(&wrong, false).text, wrong);
    }
}

#[test]
fn a_private_key_is_hidden_with_every_header_and_line_end() {
    let line = |from: usize| RANDOM.repeat(3)[from..from + 64].to_owned();
    for label in ["RSA PRIVATE KEY", "PGP PRIVATE KEY BLOCK"] {
        let begin = ["-----BEGIN ", label, "-----"].concat();
        for end in [
            "\n",
            "\r\n",
            "\\n",
            "\\r\\n",
            "\\\\n",
            "\n    ",
            "\\n\" +\n  \"",
            "\\n' + '",
        ] {
            for header in [
                "",
                "Proc-Type: 4,ENCRYPTED",
                "DEK-Info: AES-128-CBC,00",
                "Version: made up 1.0",
                "Comment: made up",
                "Hash: SHA256",
                "Charset: utf-8",
            ] {
                let head = if header.is_empty() {
                    String::new()
                } else {
                    format!("{header}{end}{end}")
                };
                let text = format!("a {begin}{end}{head}{}{end}{}{end}Qx9z", line(0), line(7));
                let out = REDACTOR.scrub_text(&text, false).text;
                assert!(out.starts_with("a [REDACTED:"), "{out}");
                for part in [&line(0)[..12], &line(7)[52..], "Qx9z"] {
                    assert!(!out.contains(part), "{header} {end:?} -> {out}");
                }
            }
        }
        // why: between its first and last line all of it is the key, however odd it looks
        let whole = format!("a {begin}\nodd, (short) lines\n$ of a key\n-----END {label}----- b");
        let out = REDACTOR.scrub_text(&whole, false).text;
        assert!(
            out.starts_with("a [REDACTED:") && out.ends_with("] b"),
            "{out}"
        );
        assert!(!out.contains("odd") && !out.contains("of a key"), "{out}");
    }
}
