use super::*;

const PICTURE: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz0123456789+/";
const SIGNATURE: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz0123456789-_";
const LETTERS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";

struct Made(u64);

impl Made {
    fn text(&mut self, from: &[u8], len: usize) -> String {
        (0..len)
            .map(|_| {
                self.0 = self
                    .0
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                char::from(from[(self.0 >> 33) as usize % from.len()])
            })
            .collect()
    }
}

fn redactor() -> Redactor {
    Redactor::compile(&RedactionPolicy::default(), [7u8; 32]).unwrap()
}

fn is_inside(before: &str, found: &str, after: &str) -> bool {
    let text = format!("{before}{found}{after}");
    is_inside_base64(&text, before.len(), before.len() + found.len())
}

#[test]
fn a_key_with_a_start_that_is_no_chance_hit_is_never_taken_for_base64() {
    let mut m = Made(1);
    for (letters, joint) in [
        (PICTURE, "/"),
        (PICTURE, "+"),
        (SIGNATURE, "-"),
        (SIGNATURE, "_"),
    ] {
        let (left, right) = (
            m.text(letters, 700) + joint,
            joint.to_owned() + &m.text(letters, 700),
        );
        let key = m.text(LETTERS, 40);
        for start in NEVER_BY_CHANCE
            .iter()
            .chain(&["AKIA", "ASIA", "dapi", "pplx"])
        {
            assert!(
                !is_inside(&left, &format!("{start}{key}"), &right),
                "{start}"
            );
        }
        assert!(is_inside(&left, &format!("ABSK{key}"), &right), "{joint}");
        assert!(is_inside(&left, &format!("ABSK{key}=="), ""), "{joint}");
    }
}

#[test]
fn only_enough_base64_on_both_sides_makes_a_chance_hit() {
    let mut m = Made(2);
    for (letters, joint, least) in [(PICTURE, "/", 300), (SIGNATURE, "-", 600)] {
        let found = format!("ABSK{}", m.text(LETTERS, 50));
        let long = m.text(letters, 900);
        let before = |n: usize| m_left(&long, n, joint);
        for (left, right, wanted) in [
            (7, 900, false),
            (8, 900, true),
            (100, least - 101, false),
            (100, least - 100, true),
            (least - 1, 0, false),
            (least, 0, true),
        ] {
            let (left, right) = (before(left), &long[..right]);
            assert_eq!(
                is_inside(&left, &found, right),
                wanted,
                "{} {}",
                left.len(),
                right.len()
            );
        }
        for (length, wanted) in [(511, false), (512, true)] {
            let found = format!("ABSK{}", m.text(letters, length - 4));
            assert_eq!(
                is_inside(&before(50), &found, &long[..50]),
                wanted,
                "{length}"
            );
        }
        let plain = "projects".repeat(120);
        assert!(!is_inside(&m_left(&plain, 700, joint), &found, &plain));
    }
}

fn m_left(long: &str, length: usize, joint: &str) -> String {
    format!("{}{joint}", &long[..length - 1])
}

#[test]
fn a_second_key_nearby_means_glued_keys_and_no_picture() {
    let mut m = Made(3);
    let (left, right) = (m.text(PICTURE, 400), m.text(PICTURE, 400));
    let key = |m: &mut Made| format!("AIza{}", m.text(LETTERS, 35));
    let (one, two) = (key(&mut m), key(&mut m));
    let (before, after) = (format!("{left}/"), format!("/{right}"));
    assert!(is_inside(&before, &one, &after));
    assert!(!is_inside(&format!("{left}/{two}/"), &one, &after));
    assert!(!is_inside(&before, &one, &format!("/{two}/{right}")));
    assert!(!is_inside(&before, &format!("{one}{two}"), &after));
}

#[test]
fn a_chance_hit_in_lines_needs_four_random_lines_of_the_same_width() {
    let mut m = Made(4);
    let found = format!("AIza{}", m.text(LETTERS, 35));
    let mut check = |letters: &[u8], width: usize, above: usize, below: usize, end: &str| {
        // why: every row gets both signs, or four rows lack one by bad luck
        let signs = String::from_utf8_lossy(&letters[letters.len() - 2..]).into_owned();
        let mut rows = |n: usize| {
            let rows = (0..n).map(|_| m.text(letters, width - 2) + &signs);
            rows.collect::<Vec<_>>()
        };
        let (above, below) = (rows(above), rows(below));
        let (left, right) = (
            m.text(letters, 9),
            m.text(letters, width - 11 - found.len()),
        );
        let joint = if letters == SIGNATURE { "-" } else { "/" };
        let before: String = above.iter().map(|row| format!("{row}{end}")).collect();
        let after: String = below.iter().map(|row| format!("{end}{row}")).collect();
        let before = format!("text{end}{before}{left}{joint}");
        is_inside(&before, &found, &format!("{joint}{right}{after}{end}--"))
    };
    for end in ["\n", "\r\n", "\\n", "\\r\\n", "\\\\n"] {
        for width in [64, 76] {
            for (above, below, wanted) in [
                (4, 0, true),
                (0, 4, true),
                (2, 2, true),
                (12, 12, true),
                (3, 0, false),
                (0, 3, false),
                (1, 2, false),
                (0, 0, false),
            ] {
                let is_hit = check(PICTURE, width, above, below, end);
                assert_eq!(is_hit, wanted, "{end:?} {width} {above} {below}");
            }
            assert!(!check(SIGNATURE, width, 8, 8, end));
            assert!(!check(b"abcdefgh", width, 8, 8, end));
        }
        assert!(!check(PICTURE, 70, 8, 8, end));
    }
}

#[test]
fn lines_are_taken_nearest_first_up_to_eight_and_only_after_a_break() {
    let run = Base64Run { signs: b"+/" };
    let rows: Vec<String> = (0..12)
        .map(|i| format!("{i:02}{}", "aB3".repeat(4)))
        .collect();
    let text = rows.join("\n");
    let (above, below) = (format!("{text}\n"), format!("\n{text}"));
    let shown = |lines: Vec<&[u8]>| -> Vec<String> {
        let lines = lines
            .iter()
            .map(|l| String::from_utf8_lossy(l).into_owned());
        lines.collect()
    };
    let mut last: Vec<String> = rows[4..].to_vec();
    last.reverse();
    assert_eq!(shown(run.lines_above(above.as_bytes(), 14)), last);
    assert_eq!(shown(run.lines_below(below.as_bytes(), 14)), rows[..8]);
    for width in [13, 15] {
        assert!(run.lines_above(above.as_bytes(), width).is_empty());
        assert!(run.lines_below(below.as_bytes(), width).is_empty());
    }
    assert!(run.lines_above(rows[0].as_bytes(), 14).is_empty());
    assert!(run.lines_below(rows[0].as_bytes(), 14).is_empty());
    let uneven = format!("{}\nshort\n{}\n", rows[0], rows[1]);
    assert_eq!(shown(run.lines_above(uneven.as_bytes(), 14)), rows[1..2]);
    let uneven = format!("\n{}\nshort\n{}", rows[0], rows[1]);
    assert_eq!(shown(run.lines_below(uneven.as_bytes(), 14)), rows[..1]);
}

#[test]
fn a_break_is_taken_off_with_all_its_backslashes() {
    let end = |text: &str| without_break_at_end(text.as_bytes()).map(<[u8]>::to_vec);
    let start = |text: &str| without_break_at_start(text.as_bytes()).map(<[u8]>::to_vec);
    for (sign, at_end, at_start) in [
        ("\n", true, true),
        ("\r", true, true),
        (r"\n", true, true),
        (r"\r", true, true),
        (r"\\n", true, true),
        (r"\\\\n", true, true),
        ("n", false, false),
        (r"\t", false, false),
        ("\\", false, false),
        (" ", false, false),
        // why: a real line end behind a backslash is the "\" of a shell line, which stands before it only
        ("\\\n", true, false),
    ] {
        let left = at_end.then(|| b"ab".to_vec());
        assert_eq!(end(&format!("ab{sign}")), left, "{sign:?}");
        let right = at_start.then(|| b"cd".to_vec());
        assert_eq!(start(&format!("{sign}cd")), right, "{sign:?}");
    }
    assert_eq!((end(""), start("")), (None, None));
}

#[test]
fn a_short_start_counts_only_behind_a_sign() {
    let picture = Base64Run { signs: b"+/" };
    let signature = Base64Run { signs: b"-_" };
    for (run, part, wanted) in [
        (&picture, "xxAIzaxx", true),
        (&picture, "xxAKIAxx", true),
        (&picture, "xxAIz", false),
        (&picture, "", false),
        (&picture, "1//xx", true),
        (&picture, "xx+1//xx", true),
        (&picture, "xx1//xx", false),
        (&signature, "hf_xx", true),
        (&signature, "xx-hf_xx", true),
        (&signature, "xx_sk-xx", true),
        (&signature, "xxhf_xx", false),
        (&signature, "-xhf_xx", false),
        (&signature, "xxghp_xx", true),
        (&signature, "xxkey_xx", true),
    ] {
        assert_eq!(run.holds_a_start(part.as_bytes()), wanted, "{part}");
    }
}

#[test]
fn random_letters_are_told_from_paths_and_lists() {
    let run = Base64Run { signs: b"+/" };
    let looks = |parts: &[&str]| {
        let parts: Vec<&[u8]> = parts.iter().map(|p| p.as_bytes()).collect();
        run.looks_random(&parts)
    };
    assert!(looks(&["aBcDeF1+/2", "GhIjKl3+/4"]));
    for (part, why) in [
        ("abcdef1+/2ghijkl3+/4", "small letters only"),
        ("ABCDEF1+/2GHIJKL3+/4", "capital letters only"),
        ("aBcDeF1+/2GhIjKl3+44", "one sign too few"),
        ("aBcDeF1+/2GhIjKl3//4", "the other sign too few"),
        ("aBcDeFg+/hGhIjKlm+/n", "no digits"),
    ] {
        assert!(!looks(&[part]), "{why}");
    }
}

#[test]
fn digits_are_counted_up_to_the_wanted_number() {
    for (text, min, wanted) in [
        ("123", 3, true),
        ("12", 3, false),
        ("a1b2c3", 3, true),
        ("a1b2c", 3, false),
        ("abcd", 3, false),
        ("", 1, false),
        ("4", 1, true),
    ] {
        assert_eq!(has_at_least_digits(text.as_bytes(), min), wanted, "{text}");
    }
}

#[test]
fn a_look_ahead_asks_for_all_its_conditions() {
    let regex = || Regex::new("abc").unwrap();
    for (also, text, wanted) in [
        (Also::ColonOrEqualsAndRegex(regex()), "abc=", true),
        (Also::ColonOrEqualsAndRegex(regex()), "abc", false),
        (Also::ColonOrEqualsAndRegex(regex()), "ab:", false),
        (Also::Regex(regex()), "abc", true),
        (Also::Regex(regex()), "ab:", false),
        (Also::ColonOrEquals, "ab:", true),
        (Also::ColonOrEquals, "ab", false),
        (Also::ByteAndDigits(b'-', 3), "1-23", true),
        (Also::ByteAndDigits(b'-', 3), "123", false),
        (Also::ByteAndDigits(b'-', 3), "-12", false),
        (Also::Digits(3), "123", true),
        (Also::Digits(3), "12-", false),
        (Also::Byte(b'@'), "a@b", true),
        (Also::Byte(b'@'), "ab", false),
        (Also::Nothing, "", true),
    ] {
        let seen = |words: u128| Seen {
            words,
            has_colon_or_equals: text.contains([':', '=']),
        };
        let without = RulePrefilter {
            words: 0,
            also: also.clone(),
        };
        assert_eq!(without.may_match(&seen(0), text), wanted, "{also:?} {text}");
        let with = RulePrefilter {
            words: 6,
            also: also.clone(),
        };
        assert_eq!(with.may_match(&seen(2), text), wanted, "{also:?} {text}");
        assert!(!with.may_match(&seen(1), text), "{also:?} {text}");
    }
}

#[test]
fn text_without_any_word_of_a_rule_costs_no_search() {
    let r = redactor();
    // why: it has a colon, a quote, a dash and digits, so only a missing word can stop a rule
    let text = "On 24-12 we met: \"all of us\", 7 people in 2 cars = fun";
    let seen = r.words.look(text);
    assert_eq!(seen.words, 0);
    for rule in &r.rules {
        assert!(!rule.prefilter.may_match(&seen, text), "{}", rule.id);
        // why: numbers have no word of their own to look for
        let by_digits = ["ssn", "credit_card"].contains(&rule.id.as_str());
        assert_eq!(rule.prefilter.words == 0, by_digits, "{}", rule.id);
    }
    let policy = RedactionPolicy {
        scrub_emails: true,
        ..RedactionPolicy::default()
    };
    let r = Redactor::compile(&policy, [7u8; 32]).unwrap();
    let mail = r.rules.iter().find(|rule| rule.id == "email").unwrap();
    assert!(!mail.prefilter.may_match(&seen, text));
}

#[test]
fn no_look_ahead_skips_a_rule_that_would_hide_something() {
    let r = redactor();
    let mut without = redactor();
    for rule in &mut without.rules {
        // why: this rule looks for "kty" on purpose, because a "d" or a "k" alone means nothing
        if rule.id != "jwk_private" {
            rule.prefilter = RulePrefilter {
                words: 0,
                also: Also::Nothing,
            };
        }
    }
    let mut m = Made(5);
    let starts = SECRET_STARTS.iter().chain(SECRET_STARTS_ANYWHERE);
    let mut pieces: Vec<String> = starts.map(|s| (*s).to_owned()).collect();
    pieces.extend(SECRET_NAMES.split('|').flat_map(|name| {
        let name = name.replace("[_-]?", "-").replace("_?", "_");
        let name = name.replace("(?:_BEDROCK)?", "_BEDROCK");
        [name.to_ascii_lowercase(), name]
    }));
    for piece in [
        "=",
        ": ",
        "\": \"",
        "'] = '",
        "[\"",
        "\"]=\"",
        " ",
        "\\n",
        "\n",
        "%22",
        "1%2f%2F0",
        "4%2f0A",
        "Authorization: Bearer ",
        "BEARER ",
        "Token ",
        "Set-Cookie: ",
        "X-API-KEY:",
        "x-Auth-token: ",
        "curl -u bob:",
        "curl --user=bob:",
        "mysqldump -p",
        "mariadb -p",
        "https://bob:",
        "@host",
        "set -x TOKEN ",
        "setx MY_SECRET ",
        "cline auth -k ",
        "--Client-Secret ",
        "--APIKEY=",
        "tid=0a1b2c3d;exp=1766400000;",
        "\"access\":\"",
        "OpenAiKey\": \"",
        "credential=",
        "4111 1111 1111 1111",
        "123-45-6789",
        "{'kty':'EC','d':'",
        "-----BEGIN PRIVATE KEY-----",
        "user_",
        "sntrys_",
        "sntryu_",
    ] {
        pieces.push(piece.to_owned());
    }
    let mut hidden = 0;
    for _ in 0..1_000 {
        let mut text = String::new();
        for _ in 0..4 {
            let at = usize::from(m.text(PICTURE, 1).as_bytes()[0]) * 131
                + usize::from(m.text(PICTURE, 1).as_bytes()[0]);
            text.push_str(&pieces[at % pieces.len()]);
            if at % 3 != 0 {
                text.push_str(&m.text(
                    if at % 2 == 0 {
                        LETTERS
                    } else {
                        b"0123456789abcdef"
                    },
                    64,
                ));
            }
        }
        let (quick, slow) = (r.scrub_text(&text, false), without.scrub_text(&text, false));
        assert_eq!(quick.text, slow.text, "{text}");
        hidden += usize::from(!slow.counts.is_empty());
    }
    assert!(hidden > 500, "only {hidden} of the texts held a secret");
}

#[test]
fn past_128_words_the_last_bit_is_shared() {
    let texts: Vec<&'static str> = (0..131).map(|i| &*format!("<{i}>").leak()).collect();
    let mut words = Words::default();
    let all = words.any(&texts);
    assert_eq!(all, u128::MAX);
    assert_eq!(words.any(&[texts[0], texts[1], texts[0]]), 3);
    assert_eq!(words.any(&[texts[129], texts[130]]), 1 << 127);
    // why: the same letters in any case are a word of their own, and it still finds a bit
    assert_eq!(words.any_case(&[texts[0]]), 1 << 127);
    let search = WordSearch::new(words).unwrap();
    assert_eq!(search.look("<0> <2>").words & !(1 << 127), 5);
    for text in ["<127>", "<130>"] {
        assert_eq!(search.look(text).words, 1 << 127, "{text}");
    }
}

#[test]
fn an_escape_keeps_its_letter_only_behind_an_odd_backslash() {
    for (before, found, wanted) in [
        ("a\\", "npm_", true),
        ("a\\\\\\", "npm_", true),
        ("a\\", "u0022", true),
        ("a\\", "sk-", false),
        ("a\\\\", "npm_", false),
        ("a", "npm_", false),
        ("", "npm_", false),
        ("a\\", "", false),
    ] {
        let text = format!("{before}{found}");
        assert_eq!(begins_in_escape(&text, before.len()), wanted, "{text}");
    }
}

#[test]
fn a_place_in_a_placeholder_is_told_from_one_beside_it() {
    let text = "a [REDACTED:custom_password:0a1b2c3d] b";
    let (open, close) = (text.find('[').unwrap(), text.find(']').unwrap());
    for at in 0..text.len() {
        let wanted = at >= open + "[REDACTED:".len() && at <= close;
        assert_eq!(inside_placeholder(text, at), wanted, "{at}");
    }
}

#[test]
fn a_value_that_ends_before_the_cut_is_no_start_of_a_secret() {
    let policy = RedactionPolicy {
        custom_rules: vec![CustomRuleSpec {
            id: "pin".into(),
            pattern: "(pin )([0-9]+)".into(),
            replace_group: Some(2),
        }],
        ..RedactionPolicy::default()
    };
    let r = Redactor::compile(&policy, [7u8; 32]).unwrap();
    assert!(r.would_hide_at("password: ", "hunt"));
    assert!(!r.would_hide_at("pin ", "123"));
    assert!(!r.would_hide_at("pin 123 password: hun", "ter"));
}

fn digits(start: &str, len: usize) -> Vec<u32> {
    let all = start.chars().chain(std::iter::repeat('0')).take(len);
    all.filter_map(|c| c.to_digit(10)).collect()
}

#[test]
fn a_card_number_begins_like_one_and_has_its_length() {
    let known: [(&[&str], &[usize]); 9] = [
        (&["4", "4999"], &[13, 16, 19]),
        (&["51", "55", "5599"], &[16]),
        (&["2221", "2500", "2720"], &[16]),
        (&["34", "37"], &[15]),
        (&["6011", "644", "649", "6499", "65"], &[16, 19]),
        (&["300", "305", "3059"], &[14, 16, 19]),
        (&["36", "38", "39"], &[14, 16, 19]),
        (&["3528", "3589"], &[16, 17, 18, 19]),
        (&["62", "6299"], &[16, 17, 18, 19]),
    ];
    for (starts, lengths) in known {
        for start in starts {
            for len in 0..25 {
                let is_card = has_known_card_iin(&digits(start, len));
                assert_eq!(is_card, lengths.contains(&len), "{start}, {len} digits");
            }
        }
    }
    for start in [
        "0", "1", "2220", "2721", "22", "28", "306", "31", "32", "33", "3527", "3590", "35", "50",
        "56", "59", "60", "6010", "6012", "61", "63", "643", "66", "7", "8", "9",
    ] {
        for len in 12..21 {
            assert!(
                !has_known_card_iin(&digits(start, len)),
                "{start}, {len} digits"
            );
        }
    }
}

#[test]
fn only_a_whole_checksum_or_id_is_exempt() {
    let hex = "0123456789abcdefABCDEF".repeat(4);
    for len in 0..80 {
        assert_eq!(
            is_exempt_hash_or_uuid(&hex[..len]),
            len == 40 || len == 64,
            "{len}"
        );
    }
    for len in [40, 64] {
        assert!(!is_exempt_hash_or_uuid(&format!("{}g", &hex[..len - 1])));
    }
    let id = "0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9";
    assert!(is_exempt_hash_or_uuid(id));
    for at in 0..id.len() {
        let mut other = id.to_owned();
        other.replace_range(at..=at, "g");
        assert!(!is_exempt_hash_or_uuid(&other), "{other}");
        if id.as_bytes()[at] == b'-' {
            other.replace_range(at..=at, "0");
            assert!(!is_exempt_hash_or_uuid(&other), "{other}");
        }
    }
    for other in [&id[1..], &format!("{id}0")] {
        assert!(!is_exempt_hash_or_uuid(other), "{other}");
    }
}

#[test]
fn only_windows_refuses_to_read_a_locked_file() {
    let error = std::io::Error::from_raw_os_error;
    assert_eq!(is_being_filled(&error(33)), cfg!(windows));
    assert!(!is_being_filled(&error(32)));
}

#[test]
fn an_unclosed_or_made_up_placeholder_never_hides_a_secret() {
    let r = Redactor::compile(&RedactionPolicy::default(), [7u8; 32]).unwrap();
    let gh = format!("ghp_{}", "0".repeat(36));
    let ant = format!("sk-ant-api03-{}", "A".repeat(88));

    // Exact PoC: bare unclosed [REDACTED: within 48 bytes before a real secret
    let raw = format!("note=[REDACTED: see token GITHUB_TOKEN={gh}");
    let out = r.scrub_text(&raw, false).text;
    assert!(!out.contains(&gh), "unclosed marker let token leak: {out}");

    // Multiple secrets within 48 bytes after an unclosed marker
    let two = format!("[REDACTED: {gh} {ant}");
    let out = r.scrub_text(&two, false).text;
    assert!(!out.contains(&gh) && !out.contains(&ant), "{out}");

    // Unclosed valid-looking prefix right before a secret
    let almost = format!("[REDACTED:github_token:0a1b2c3d {gh}");
    let out = r.scrub_text(&almost, false).text;
    assert!(!out.contains(&gh), "{out}");

    // Forged closed markers that carry a secret or unknown rule id
    for forged in [
        format!("[REDACTED:{gh}]"),
        format!("[REDACTED:{gh}:0a1b2c3d]"),
        format!("[REDACTED:github_token:ZZZZZZZZ] {gh}"),
    ] {
        let out = r.scrub_text(&forged, false).text;
        assert!(!out.contains(&gh), "forged marker leaked ({forged}): {out}");
    }

    // Named password starting with unclosed or unknown-rule marker
    for named in [
        "PASSWORD=[REDACTED:hunter2secretword",
        "PASSWORD=\"[REDACTED: hunter2secretword\"",
        "PASSWORD=[REDACTED:hunter2secretword:0a1b2c3d]",
    ] {
        let out = r.scrub_text(named, false).text;
        assert!(!out.contains("hunter2secretword"), "{named} -> {out}");
    }

    // JWK private "d" and HTTP header JSON value starting with unclosed marker
    let jwk = r#"{"kty":"EC","d":"[REDACTED:super_secret_jwk_private_key_12345"}"#;
    let out = r.scrub_json_str(jwk, false).unwrap().text;
    assert!(!out.contains("super_secret_jwk_private_key_12345"), "{out}");

    let hdr = r#"["X-API-Key:","[REDACTED:secret_header_value_12345"]"#;
    let out = r.scrub_json_str(hdr, false).unwrap().text;
    assert!(!out.contains("secret_header_value_12345"), "{out}");

    let auth = "[REDACTED: Authorization: Bearer secret_header_value_12345";
    let out = r.scrub_text(auth, false).text;
    assert!(!out.contains("secret_header_value_12345"), "{out}");

    // Positive controls: real closed placeholders stay idempotent and never suppress later secrets
    let once = r.scrub_text(&format!("GITHUB_TOKEN={gh}"), false).text;
    assert!(!once.contains(&gh));
    let twice = r.scrub_text(&once, false);
    assert_eq!(twice.text, once);
    assert!(twice.counts.is_empty());

    let after_real = format!("{once} GITHUB_TOKEN={gh}");
    let out = r.scrub_text(&after_real, false).text;
    assert!(!out.contains(&gh), "{out}");

    // Prefix-masked longer password still masks its tail
    let with_tail = format!("PASSWORD={gh}_extra_secret_tail");
    let out = r.scrub_text(&with_tail, false).text;
    assert!(
        !out.contains(&gh) && !out.contains("_extra_secret_tail"),
        "{out}"
    );

    // Unclosed marker must not make inside_placeholder return true
    let unclosed = "a [REDACTED: see token b";
    for at in 0..unclosed.len() {
        assert!(!inside_placeholder(unclosed, at), "{at}");
    }
}

#[test]
fn a_long_custom_rule_placeholder_is_still_idempotent() {
    let long_id = "very_long_custom_secret_rule_name_for_placeholder_test_01";
    let policy = RedactionPolicy {
        custom_rules: vec![CustomRuleSpec {
            id: long_id.into(),
            pattern: r"MYSEC_[A-Z0-9]{12}".into(),
            replace_group: None,
        }],
        ..RedactionPolicy::default()
    };
    let r = Redactor::compile(&policy, [9u8; 32]).unwrap();
    let once = r.scrub_text("tok=MYSEC_ABCDEF123456", false).text;
    assert!(
        once.contains(&format!("[REDACTED:custom_{long_id}:")),
        "{once}"
    );
    let twice = r.scrub_text(&once, false);
    assert_eq!(twice.text, once);
    assert!(twice.counts.is_empty());
}
