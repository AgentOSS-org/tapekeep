use tapekeep_redact::{RedactError, RedactionPolicy, Redactor, is_start_of_secret};

const LETTERS: &str = "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
const DASHED: &str = "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789-_";
const DOTTED: &str = "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789-_.";
const HEX: &str = "0123456789abcdef";
const PLACES: &[(&str, &str)] = &[
    ("in a sentence", "the key is {} ok"),
    ("exported", "export MY_TOOL_API_KEY={}"),
    ("in JSON", "{\"key@https://tool.example/\":\"{}\"}"),
    ("in a header", "Authorization: Bearer {}"),
    ("in a log line", "login gave {}"),
    ("in YAML", "token: {}"),
    ("after a printed line end", "{\"out\":\"done\\n{}\\nbye\"}"),
    ("after a printed tab", "name\\t{}\\tactive"),
    ("after a printed return", "50%\\r{}\\r"),
    (
        "in JSON inside JSON",
        "{\"arguments\":\"{\\\"cmd\\\":\\\"login\\\\n{}\\\\n\\\"}\"}",
    ),
    ("in true colour", "\u{1b}[38;2;155;187;187m{}\u{1b}[K"),
    ("after a cleared line", "\u{1b}[K{}"),
    ("after an escaped sign", "{\"html\":\"\\u0022{}\\u0022\"}"),
    ("in a web address", "https:~~a.example/?q=%22{}%22"),
    ("in colour", "\u{1b}[1;32m{}\u{1b}[0m"),
];

struct Made(u64);

impl Made {
    fn text(&mut self, from: &str, len: usize) -> String {
        let from = from.as_bytes();
        (0..len)
            .map(|_| {
                self.0 = self
                    .0
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                from[(self.0 >> 33) as usize % from.len()] as char
            })
            .collect()
    }

    fn jwt(&mut self) -> String {
        let head = ["ey", "JhbGciOiJSUzI1NiJ9"].concat();
        let (claims, sign) = (self.text(LETTERS, 80), self.text(LETTERS, 86));
        format!("{head}.eyJ{claims}.{sign}")
    }
}

fn redactor() -> Result<Redactor, RedactError> {
    Redactor::compile(&RedactionPolicy::default(), [7u8; 32])
}

fn shows(out: &str, secret: &str) -> bool {
    secret
        .as_bytes()
        .windows(12)
        .skip(12)
        .any(|part| out.contains(&*String::from_utf8_lossy(part)))
}

fn keys(m: &mut Made) -> Vec<(&'static str, String)> {
    let mut key = |start: [&str; 2], from: &str, len: usize| {
        format!("{}{}{}", start[0], start[1], m.text(from, len))
    };
    let mut all = vec![
        (
            "Claude Code API key",
            key(["sk-ant-", "api03-"], LETTERS, 95),
        ),
        (
            "Claude Code sign-in",
            key(["sk-ant-", "oat01-"], LETTERS, 95),
        ),
        (
            "Claude Code renewal",
            key(["sk-ant-", "ort01-"], LETTERS, 95),
        ),
        ("Codex API key", key(["sk-", "proj-"], LETTERS, 120)),
        ("Codex personal token", key(["a", "t-"], LETTERS, 60)),
        ("Cursor", key(["crs", "r_"], HEX, 64)),
        ("Copilot sign-in", key(["gh", "o_"], LETTERS, 36)),
        ("Copilot in VS Code", key(["gh", "u_"], LETTERS, 36)),
        (
            "Copilot fine-grained",
            key(["github_", "pat_"], LETTERS, 82),
        ),
        ("Gemini API key", key(["AI", "za"], LETTERS, 35)),
        ("Gemini new API key", key(["A", "Q."], LETTERS, 50)),
        ("Gemini sign-in", key(["ya", "29."], LETTERS, 180)),
        ("Gemini renewal", key(["1/", "/0"], LETTERS, 95)),
        ("OpenRouter", key(["sk-or-", "v1-"], HEX, 64)),
        ("Kilo personal token", key(["kilo_", "pat_"], LETTERS, 40)),
        ("Kilo bot", key(["kilo_", "bot_"], LETTERS, 40)),
        ("Cursor, older", key(["ke", "y_"], HEX, 64)),
        ("Cursor with dashes", key(["crs", "r_"], DASHED, 64)),
        ("Grok with dashes", key(["xa", "i-"], DASHED, 80)),
        ("Copilot in an app", key(["gh", "s_"], DOTTED, 520)),
        ("Bedrock", key(["AB", "SK"], LETTERS, 128)),
        ("Goose with Databricks", key(["da", "pi"], HEX, 32)),
        ("Grok", key(["xa", "i-"], LETTERS, 80)),
    ];
    let id = key(["sgamp_", "user_"], LETTERS, 26);
    all.push(("Amp", key([&id, "_"], HEX, 64)));
    all.push(("Amp short", key(["sga", "mp_"], LETTERS, 40)));
    let session = key(["sk-ant-", "cc-"], LETTERS, 40);
    let session = key([&session, "."], LETTERS, 60);
    all.push(("Claude Code session", key([&session, "."], LETTERS, 43)));
    all.push(("sign-in as a JWT", m.jwt()));
    all.push(("Cline sign-in", ["workos:", &m.jwt()].concat()));
    let tail = m.text(HEX, 64);
    let id = m.text(HEX, 32);
    all.push((
        "Copilot chat token",
        format!("tid={id};exp=1766400000;sku=pro;st=dotcom;chat=1:{tail}"),
    ));
    all
}

#[test]
fn every_tools_own_keys_are_hidden_wherever_they_stand() {
    let r = redactor().unwrap();
    let mut open = Vec::new();
    for (tool, key) in keys(&mut Made(11)) {
        for (place, shape) in PLACES {
            let text = shape.replace("{}", &key).replace("~~", "//");
            let raw = serde_json::json!({ "message": text }).to_string();
            if shows(&r.scrub_text(&text, false).text, &key)
                || shows(&r.scrub_json_str(&raw, false).unwrap().text, &key)
            {
                open.push(format!("{tool}, {place}"));
            }
        }
    }
    assert!(open.is_empty(), "shown:\n{}", open.join("\n"));
}

#[test]
fn half_of_a_tools_key_is_recognised() {
    let r = redactor().unwrap();
    for (tool, key) in keys(&mut Made(31)) {
        let key = key.trim_start_matches("workos:");
        // why: this one starts with an account id and a date, and only its end is secret
        let start = if tool == "Copilot chat token" { 52 } else { 13 };
        for cut in start..key.len() {
            let half = &key[..cut];
            for before in ["done\\n", "a\\u0022", "?q=%3D", "\u{1b}[38;2;1;2;3m"] {
                assert!(
                    is_start_of_secret(before, half) || tool == "Copilot chat token",
                    "{before}"
                );
            }
            assert!(
                is_start_of_secret("the key is ", half)
                    || !r
                        .scrub_text(&format!("the key is {half}"), false)
                        .counts
                        .is_empty(),
                "{tool}, {cut} characters"
            );
        }
    }
}

#[test]
fn ordinary_text_that_looks_a_little_like_a_key_stays() {
    let r = redactor().unwrap();
    for ordinary in [
        "crates/codegen/xai-grok-pager/docs/user-guide/02-authentication.md",
        "use xai-grok-login, crsr_position and kilo_mcp_tool",
        "see at-rule-no-unknown and look at-the-very-long-dashed-name-of-this-page",
        "the AQ. of this and dapi_client.connect()",
        "https://docs.example/a1//0/index.html",
        r#"{"access":"read-only-for-everybody-in-the-team","refresh":"every-thirty-minutes-or-so"}"#,
        r#"{"access":"public","refresh":"2026-12-22T10:00:00.000Z"}"#,
        "GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}",
        "MAX_TOKEN: 4096, NEXT_TOKEN: see-the-page-about-tokens-in-the-docs",
        "agent --api-key $CURSOR_API_KEY --print",
        "agent --api-key <key> or --api-key ${MY_VERY_LONG_KEY_NAME}",
        "tid=17; exp=3",
        "branch feat/look-at-JIRA-4821-Fix-Login-Page-On-Safari-17",
        "f?tid=100200300400;page=2;sort=asc;view=thread;highlight=true",
        "agent --api-key <CURSOR_API_KEY_FROM_DASHBOARD> or YOUR_CURSOR_API_KEY_HERE",
        "agent --api-key YOUR_CURSOR_API_KEY_HERE, or --api-key %CURSOR_API_KEY%",
        "agent --api-key $env:CURSOR_API_KEY, --api-key authenticates-the-request",
        "GH_TOKEN: process.env.GITHUB_TOKEN_V2,",
        "a bearer authentication-scheme-description and set -x MY_TOKEN $OTHER_TOKEN",
        "const openAiKey = config.get(\"openAiKey\")",
    ] {
        assert_eq!(r.scrub_text(ordinary, false).text, ordinary);
    }
    let checksum = format!("{{\"id_token\":\"{}\"}}", "3f78a0b1".repeat(5));
    assert_eq!(r.scrub_text(&checksum, false).text, checksum);
}

#[test]
fn every_tools_sign_in_file_is_hidden() {
    let r = redactor().unwrap();
    let mut m = Made(23);
    let mut open = Vec::new();
    for (tool, file) in [
        ("Claude Code", r#"{"claudeAiOauth":{"accessToken":"#.to_owned() + r#""{}","refreshToken":"{}","expiresAt":1}}"#),
        ("Codex", r#"{"OPENAI_API_KEY":"{}","tokens":{"id_token":"{}","access_token":"{}","refresh_token":"{}"}}"#.into()),
        ("Codex agent", r#"{"agent_identity":{"agent_private_key":"{}"},"personal_access_token":"{}"}"#.into()),
        ("Cursor", r#"{"accessToken":"{}","refreshToken":"{}","apiKey":"{}"}"#.into()),
        ("Copilot in VS Code", r#"{"github.com:x":{"user":"bob","oauth_token":"{}"}}"#.into()),
        ("OpenCode, Kilo and Pi", r#"{"a":{"type":"oauth","refresh":"{}","access":"{}","expires":1},"b":{"type":"api","key":"{}"}}"#.into()),
        ("OpenCode, a site", r#"{"https:~~a.example":{"type":"wellknown","key":"MY_KEY","token":"{}"}}"#.into()),
        ("Gemini", r#"{"access_token":"{}","refresh_token":"{}","id_token":"{}","token_type":"Bearer"}"#.into()),
        ("Gemini MCP", r#"{"token":{"accessToken":"{}","refreshToken":"{}"}}"#.into()),
        ("Cline", r#"{"openRouterApiKey":"{}","cline:clineAccountId":"{\"idToken\":\"{}\",\"refreshToken\":\"{}\"}"}"#.into()),
        ("Roo", r#"{"clientToken":"{}","kilocodeToken":"{}","codeIndexOpenAiKey":"{}","awsSecretKey":"{}","awsSessionToken":"{}"}"#.into()),
        ("Amp", r#"{"apiKey@https:~~ampcode.com/":"{}"}"#.into()),
        ("Grok", r#"{"https:~~auth.x.ai":{"key":"{}","auth_mode":"oidc","refresh_token":"{}"}}"#.into()),
        ("Amp on another server", r#"{"apiKey@https:~~amp.example/":"{}"}"#.into()),
        ("Cursor, command line", "cursor-agent --api-key {} --print hi".into()),
        ("Cursor, saved command", r#"["cursor-agent","--api-key","{}"]"#.into()),
        ("Cline, commands", "cline auth -p x -k {}\ncline auth --apikey {}\n".into()),
        ("any tool, MCP", r#"{"headers":{"Authorization":"Bearer {}"}}"#.into()),
        ("Codex, MCP", "http_headers = { \"Authorization\" = \"Bearer {}\" }\nexperimental_bearer_token = \"{}\"\nenv = { \"MY_API_KEY\" = \"{}\" }".into()),
        ("Claude Code with Bedrock", r#"{"env":{"AWS_BEARER_TOKEN_BEDROCK":"{}"}}"#.into()),
        ("shells", "set -gx OPENAI_API_KEY {}\nset -x GH_TOKEN {}\nsetx OPENAI_API_KEY \"{}\"\n".into()),
        ("Python", "os.environ[\"OPENAI_API_KEY\"] = \"{}\"\nos.environ['GH_TOKEN'] = '{}'\n".into()),
        ("Goose", "OPENROUTER_API_KEY: {}\nDATABRICKS_TOKEN: {}\nSNOWFLAKE_TOKEN: '{}'\n".into()),
        ("Aider", "openai-api-key: {}\napi-key:\n  - gemini={}\n  - other={}\n".into()),
    ] {
        let file = file.replace("~~", "//");
        let parts: Vec<&str> = file.split("{}").collect();
        let secrets: Vec<String> = parts[1..].iter().map(|_| m.text(LETTERS, 48)).collect();
        let mut text = parts[0].to_owned();
        for (secret, part) in secrets.iter().zip(&parts[1..]) {
            text.push_str(secret);
            text.push_str(part);
        }
        let quoted = serde_json::json!({ "stdout": text }).to_string();
        let pretty = serde_json::from_str::<serde_json::Value>(&text)
            .map(|v| serde_json::to_string_pretty(&v).unwrap())
            .unwrap_or_else(|_| text.clone());
        for (how, text) in [("as it is", &text), ("indented", &pretty), ("quoted", &quoted)] {
            let plain = r.scrub_text(text, false).text;
            let json = r.scrub_json_str(text, false).unwrap().text;
            for (n, secret) in secrets.iter().enumerate() {
                if shows(&plain, secret) || shows(&json, secret) {
                    open.push(format!("{tool}, {how}, secret {}", n + 1));
                }
            }
        }
    }
    assert!(open.is_empty(), "shown:\n{}", open.join("\n"));
}
