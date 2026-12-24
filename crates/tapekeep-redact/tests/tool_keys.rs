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
    (
        "in two true colours",
        "\u{1b}[1;4;38;2;155;187;187;48;2;100;110;120m{}\u{1b}[K",
    ),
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
    for (service, start, from, len) in [
        ("Codex renewal", ["r", "t_"], DASHED, 90),
        ("Google sign-in code", ["4/", "0A"], DASHED, 70),
        ("Google renewal, another", ["1/", "/1"], DASHED, 95),
        (
            "Google sign-in code in an address",
            ["4%2F", "0A"],
            DASHED,
            70,
        ),
        ("Google renewal in an address", ["1%2F", "%2F0"], DASHED, 95),
        ("Groq", ["gs", "k_"], LETTERS, 52),
        ("Perplexity", ["ppl", "x-"], LETTERS, 48),
        ("Fireworks", ["f", "w_"], LETTERS, 24),
        ("Cerebras", ["cs", "k-"], LETTERS, 48),
        ("NVIDIA", ["nva", "pi-"], DASHED, 64),
        ("Replicate", ["r", "8_"], LETTERS, 37),
        ("Vercel", ["vc", "p_"], LETTERS, 56),
        ("Vercel gateway", ["vc", "k_"], LETTERS, 56),
        ("Tavily", ["tvl", "y-"], LETTERS, 32),
        ("Tavily, for development", ["tvly-", "dev-"], LETTERS, 32),
        ("Notion", ["nt", "n_"], LETTERS, 46),
        ("Linear", ["lin_", "api_"], LETTERS, 40),
        ("Sentry", ["sntr", "yu_"], HEX, 64),
        ("Figma", ["fig", "d_"], DASHED, 40),
        ("Supabase", ["sb", "p_"], HEX, 40),
        ("Supabase project", ["sb_", "secret_"], DASHED, 31),
        ("GitHub, installed app", ["gh", "s_"], LETTERS, 24),
        ("GitHub, renewal", ["gh", "r_"], LETTERS, 36),
        ("GitHub, classic", ["gh", "p_"], LETTERS, 36),
        ("GitLab", ["glp", "at-"], DASHED, 26),
        ("Stripe", ["sk_", "live_"], LETTERS, 24),
        ("Stripe, test", ["sk_", "test_"], LETTERS, 24),
        ("Stripe, restricted", ["rk_", "live_"], LETTERS, 24),
        ("Stripe, restricted test", ["rk_", "test_"], LETTERS, 24),
        ("Slack, app", ["xap", "p-"], LETTERS, 40),
        ("Slack, bot", ["xox", "b-"], LETTERS, 40),
        ("Slack, person", ["xox", "p-"], LETTERS, 40),
        ("Slack, workspace", ["xox", "a-"], LETTERS, 40),
        ("Slack, renewal", ["xox", "r-"], LETTERS, 40),
        ("Slack, session", ["xox", "s-"], LETTERS, 40),
        ("Slack, export", ["xox", "e-"], LETTERS, 40),
        ("Slack, older", ["xox", "o-"], LETTERS, 40),
        (
            "Slack, webhook",
            ["hooks.slack", ".com/services/"],
            LETTERS,
            40,
        ),
        ("Hugging Face", ["h", "f_"], LETTERS, 34),
        ("Tapekeep, sending", ["tk_", "ing_"], DASHED, 40),
        ("Tapekeep, reading", ["tk_", "rd_"], DASHED, 40),
        ("Tapekeep, MCP", ["tk_", "mcp_"], DASHED, 40),
        ("Tapekeep, export", ["tk_", "exp_"], DASHED, 40),
        ("Tapekeep, admin", ["tk_", "adm_"], DASHED, 40),
        ("Google app", ["GOC", "SPX-"], DASHED, 28),
        ("npm", ["np", "m_"], LETTERS, 36),
        ("PyPI", ["py", "pi-"], DASHED, 70),
        ("webhook signature", ["wh", "sec_"], LETTERS, 32),
        ("DigitalOcean app", ["doo", "_v1_"], HEX, 64),
        ("DigitalOcean", ["dop", "_v1_"], HEX, 64),
        ("DigitalOcean renewal", ["dor", "_v1_"], HEX, 64),
    ] {
        all.push((service, key(start, from, len)));
    }
    let sentry = key(["sntr", "ys_"], LETTERS, 120);
    all.push(("Sentry, company", key([&sentry, "_"], LETTERS, 43)));
    let sendgrid = key(["S", "G."], DASHED, 22);
    all.push(("SendGrid", key([&sendgrid, "."], DASHED, 43)));
    let id = key(["sgamp_", "user_"], LETTERS, 26);
    all.push(("Amp", key([&id, "_"], HEX, 64)));
    all.push(("Amp short", key(["sga", "mp_"], LETTERS, 40)));
    let session = key(["sk-ant-", "cc-"], LETTERS, 40);
    let session = key([&session, "."], LETTERS, 60);
    all.push(("Claude Code session", key([&session, "."], LETTERS, 43)));
    let session = key(["sk-ant-", "ccsr-"], LETTERS, 40);
    let session = key([&session, "."], LETTERS, 60);
    all.push(("Claude Code session, renewal", session));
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
fn amazons_short_keys_are_hidden_wherever_they_stand() {
    let r = redactor().unwrap();
    let mut m = Made(12);
    for start in [["AK", "IA"], ["AS", "IA"]] {
        let body = m.text("ABCDEFGHIJKLMNOPQRSTUVWXYZ234567", 16);
        let key = [&start.concat(), body.as_str()].concat();
        for (place, shape) in PLACES {
            let text = shape.replace("{}", &key).replace("~~", "//");
            assert!(!r.scrub_text(&text, false).text.contains(&body), "{place}");
        }
        assert!(!r.scrub_text(&key, false).text.contains(&body));
    }
}

#[test]
fn keys_glued_to_each_other_are_hidden_wherever_they_stand() {
    let r = redactor().unwrap();
    let mut m = Made(14);
    let capitals = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    for (start, letters, length) in [
        (["AK", "IA"], capitals, 16),
        (["AS", "IA"], capitals, 16),
        (["AI", "za"], LETTERS, 35),
        (["da", "pi"], HEX, 32),
    ] {
        let bodies = [(); 3].map(|()| m.text(letters, length));
        let glued: String = bodies.iter().map(|b| start.concat() + b).collect();
        for (place, shape) in PLACES {
            let text = shape.replace("{}", &glued).replace("~~", "//");
            let out = r.scrub_text(&text, false).text;
            assert!(!bodies.iter().any(|b| out.contains(b)), "{start:?} {place}");
        }
    }
}

#[test]
fn a_key_that_is_the_whole_text_is_hidden() {
    let r = redactor().unwrap();
    for (tool, key) in keys(&mut Made(13)) {
        assert!(!shows(&r.scrub_text(&key, false).text, &key), "{tool}");
    }
}

#[test]
fn half_of_a_tools_key_is_recognised() {
    let r = redactor().unwrap();
    for (tool, key) in keys(&mut Made(31)) {
        let key = key.trim_start_matches("workos:");
        // why: these start with an account id and a date, or with an address, and only their end is secret
        let start = match tool {
            "Copilot chat token" => 52,
            "Slack, webhook" => 25,
            _ => 13,
        };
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
        "vercel, vercel_deploy_hook_for_the_preview_branch_2 and vck_...",
        "gsk_your_groq_api_key_here, tvly-YOUR_API_KEY, tvly-your-api-key-from-the-dashboard-2026",
        "model pplx-decider-flash-v1.3 or pplx-70b-online",
        "rt_mutex_adjust_prio_chain_with_deadlock_detection_and_timeout_v2(lock, 1)",
        "fw_download_progress_callback_v2 and r8_shrinker_rules_for_release_builds",
        "sb_secret_key_for_the_edge_function_runtime_v2, sbp_table_partition_2",
        "https://a.example/v1//a-long-name-of-a-page-about-many-things-2026.html",
        "score 4/0 and 24/0A, lin_api_client, ntn_page_id, figd_plugin",
        "mcp add x --client-secret (you are asked for it), --client-secret $MY_CLIENT_SECRET",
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
        ("Claude Code, MCP", "claude mcp add x --client-secret {}\nclaude mcp add x --client-secret={} --client-id y".into()),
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

#[test]
fn long_base64_that_holds_the_beginning_of_a_key_by_chance_stays_whole() {
    let r = redactor().unwrap();
    let mut m = Made(41);
    let picture = [LETTERS, "01+/"].concat();
    let signature = [LETTERS, "01-_"].concat();
    let in_a_picture = [
        ("1//0", LETTERS, 35),
        ("1//1", LETTERS, 35),
        ("4/0A", LETTERS, 45),
        ("ABSK", LETTERS, 120),
        ("AIza", LETTERS, 35),
    ];
    let in_a_signature = [
        ("sk-", LETTERS, 48),
        ("hf_", LETTERS, 34),
        ("rt_", LETTERS, 70),
        ("fw_", LETTERS, 24),
        ("r8_", LETTERS, 37),
        ("ghp_", LETTERS, 36),
        ("npm_", LETTERS, 36),
        ("AIza", LETTERS, 35),
    ];
    let both = [
        (&picture, "/", &in_a_picture[..]),
        (&picture, "+", &in_a_picture[..]),
        (&signature, "-", &in_a_signature[..]),
    ];
    for (base64, joint, starts) in both {
        for &(start, letters, length) in starts {
            for (before, after) in [(8, 900), (900, 900), (900, 9), (700, 300)] {
                let (left, right) = (m.text(base64, before), m.text(base64, after));
                let key = m.text(letters, length);
                let long = format!("{left}{joint}{start}{key}{joint}{right}");
                for text in [
                    format!("data:image/png;base64,{long}=="),
                    format!("{{\"signature\":\"{long}\"}}"),
                    format!("{{\\\"data\\\":\\\"{long}\\\"}}"),
                ] {
                    assert_eq!(r.scrub_text(&text, false).text, text, "{start}");
                }
            }
        }
    }
    for (start, letters, length) in in_a_picture {
        for width in [64, 76] {
            let long = m.text(&picture, width * 20);
            let key = format!("{start}{}/", m.text(letters, length));
            if key.len() + 9 > width {
                continue;
            }
            for at in [8, width * 9 + 9, width * 10 - key.len()] {
                let mut long = long.clone();
                long.replace_range(at..at + key.len(), &key);
                long.replace_range(at - 1..at, "/");
                for line_end in ["\n", "\r\n", "\\n", "\\\\n"] {
                    let lines: Vec<&str> = (0..20).map(|i| &long[i * width..][..width]).collect();
                    let text = format!("base64{line_end}{line_end}{}==", lines.join(line_end));
                    assert_eq!(r.scrub_text(&text, false).text, text, "{start} {width}");
                }
            }
        }
    }
}

#[test]
fn a_key_beside_long_base64_or_in_a_long_path_is_hidden() {
    let r = redactor().unwrap();
    let mut m = Made(42);
    let capitals = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let keys = [
        ["AK", "IA", &m.text(capitals, 16)].concat(),
        ["AI", "za", &m.text(LETTERS, 35)].concat(),
        ["da", "pi", &m.text(HEX, 32)].concat(),
        ["1/", "/0", &m.text(LETTERS, 60)].concat(),
        ["sk", "-", &m.text(LETTERS, 48)].concat(),
        ["sk", "-", &m.text(LETTERS, 317)].concat(),
        ["hf", "_", &m.text(LETTERS, 34)].concat(),
    ];
    let picture = m.text(&[LETTERS, "01+/"].concat(), 760);
    let lines = |end: &str| {
        let lines: Vec<&str> = (0..10).map(|i| &picture[i * 76..][..76]).collect();
        lines.join(end)
    };
    for key in keys {
        for text in [
            format!("{picture}=={key}"),
            format!("{picture}={key}={picture}"),
            format!("{picture} {key} {picture}"),
            format!("{picture}\n{key}"),
            format!("{picture}\\n{key}"),
            format!("{key}\n{picture}"),
            format!("{}\n{key}", lines("\n")),
            format!("{picture}\n{key}\n{picture}"),
            format!("{picture}\\n{key}\\n{picture}"),
            format!("{picture}\\u0022{key}\\u0022{picture}"),
            format!("{}\n{key}\n{}", lines("\n"), lines("\n")),
            format!("{}\\n{key}\\n{}", lines("\\n"), lines("\\n")),
            format!("{}\nkeys/{key}\n", lines("\n")),
            format!("{{\"image\":\"{picture}\",\"value\":\"{key}\"}}"),
            format!("{key}\n{key}\n{key}\n{key}\n{key}\n{key}"),
            format!("-{key}\n-{key}\n-{key}\n-{key}\n-{key}"),
            format!("keys: {}", [key.as_str(); 12].join("/")),
            format!("+{key}\n+{key}\n+{key}\n+{key}\n+{key}"),
            format!("+{key}\\n+{key}\\n+{key}\\n+{key}\\n+{key}"),
            format!(
                "{ids}\n{key}\n{ids}",
                ids = [(); 4].map(|()| m.text(LETTERS, key.len())).join("\n")
            ),
            format!(
                "/files/{}/{key}",
                [(); 5].map(|()| m.text(LETTERS, 43)).join("/")
            ),
            format!("MY_CI_2-Token4-{key}"),
            format!(
                "/home/tester/{}{key}/current/values",
                "projects/website/".repeat(20)
            ),
            format!(
                "https://a.example/{}{key}",
                "Projects/myWebsite/".repeat(20)
            ),
            format!("https://a.example/?next=https%3A%2F%2Fb.example%2Fkey%3D{key}%26state%3Dabc"),
        ] {
            let hidden = r.scrub_text(&text, false).text;
            assert!(!hidden.contains(&key[6..]), "{} in {text:.60}", &key[..4]);
        }
    }
    for (start, letters, length, glue) in [
        ("hf_", LETTERS, 34, "-"),
        ("ghp_", LETTERS, 36, "-"),
        ("gsk_", LETTERS, 52, "+"),
        ("AIza", LETTERS, 35, ""),
        ("AKIA", capitals, 16, ""),
        ("dapi", HEX, 32, ""),
    ] {
        let keys: Vec<String> = (0..12)
            .map(|_| [start, &m.text(letters, length)].concat())
            .collect();
        let hidden = r
            .scrub_text(&format!("keys {}", keys.join(glue)), false)
            .text;
        assert!(
            keys.iter().all(|key| !hidden.contains(&key[6..])),
            "{start}"
        );
    }
}

#[test]
fn a_line_that_completes_the_start_of_a_key_leaves_the_entry_valid() {
    let r = redactor().unwrap();
    let mut m = Made(41);
    for (line_end, start, length) in [
        ("\n", "pm_", 36),
        ("\n", "tn_", 46),
        ("\r", "t_", 90),
        ("\r", "8_", 37),
        ("\u{c}", "w_", 24),
        ("\t", "vly-", 32),
    ] {
        let line = [start, &m.text(LETTERS, length)].concat();
        let raw = serde_json::json!({"output": format!("first{line_end}{line}\nlast")}).to_string();
        let hidden = r.scrub_json_str(&raw, false).unwrap().text;
        let entry: serde_json::Value = serde_json::from_str(&hidden).expect(&hidden);
        let output = entry["output"].as_str().unwrap();
        assert!(output.starts_with(&format!("first{line_end}")), "{hidden}");
        assert!(output.ends_with("\nlast"), "{hidden}");
    }
    for key in [
        format!("npm_{}", m.text(LETTERS, 36)),
        format!("ntn_{}", m.text(LETTERS, 46)),
    ] {
        for path in [format!("C:\\{key}"), format!("C:\\\\{key}\\\\x")] {
            let hidden = r.scrub_text(&path, false).text;
            assert!(!hidden.contains(&key[4..16]), "{hidden}");
        }
    }
}

#[test]
fn a_named_secret_is_hidden_to_its_end_although_it_starts_with_a_key() {
    let r = redactor().unwrap();
    let mut m = Made(43);
    for (start, length) in [("gsk_", 52), ("csk-", 48), ("ntn_", 46), ("rt_", 90)] {
        for sign in ["|", ".", "/", "+", "!", "@", "$", "=", "%3A"] {
            for named in [
                "PASSWORD={}",
                "SECRET_KEY: {}",
                "{\"api_key\":\"{}\"}",
                "os.environ['API_KEY'] = '{}'",
                "MY_TOKEN={}",
            ] {
                let rest = m.text(LETTERS, 28);
                let secret = [start, &m.text(LETTERS, length), sign, &rest].concat();
                let hidden = r.scrub_text(&named.replace("{}", &secret), false).text;
                assert!(!hidden.contains(&rest[4..12]), "{hidden}");
            }
        }
    }
}

#[test]
fn named_secret_tails_are_hidden_in_text_and_raw_json() {
    let r = redactor().unwrap();
    let mut m = Made(101);
    let mut cases = 0;
    for (start, len) in [
        ("gsk_", 52),
        ("pplx-", 48),
        ("fw_", 24),
        ("csk-", 48),
        ("r8_", 37),
        ("vck_", 48),
        ("vcp_", 48),
        ("vci_", 48),
        ("ntn_", 46),
        ("lin_api_", 40),
        ("sbp_", 40),
        ("tvly-", 32),
        ("sb_secret_", 40),
        ("figd_", 40),
        ("nvapi-", 40),
        ("4/0A", 50),
        ("rt_", 90),
    ] {
        for sign in ["|", ".", "/", "+", "!", "@", "$", "=", "%3A"] {
            for named in [
                "PASSWORD={}",
                "SECRET_KEY: {}",
                "{\"api_key\":\"{}\"}",
                "os.environ['API_KEY'] = '{}'",
                "MY_TOKEN={}",
                "{\"password\":\"{}\"}",
                "export API_KEY={}",
            ] {
                for _ in 0..5 {
                    let tail = m.text(LETTERS, 28);
                    let secret = format!("{start}{}{sign}{tail}", m.text(LETTERS, len));
                    let input = named.replace("{}", &secret);
                    let raw = serde_json::json!({"output": input}).to_string();
                    let text = r.scrub_text(&input, false).text;
                    let json = r.scrub_json_str(&raw, false).unwrap().text;
                    assert!(!text.contains(&tail), "{start} {sign} {named}");
                    assert!(!json.contains(&tail), "raw: {start} {sign} {named}");
                    serde_json::from_str::<serde_json::Value>(&json).unwrap();
                    cases += 1;
                }
            }
        }
    }
    assert_eq!(cases, 5355);
}

#[test]
fn url_passwords_with_empty_usernames_are_hidden_without_harming_urls() {
    let r = redactor().unwrap();
    let mut m = Made(103);
    let random = [LETTERS, "01+/"].concat();
    let embedded = format!(
        "{}/AIza{}/{}",
        m.text(&random, 400),
        m.text(LETTERS, 35),
        m.text(&random, 400)
    );
    // why: an unescaped slash would end the URL authority
    let embedded = embedded.replace('/', "_").replace('+', "-");
    let passwords = [
        "InventedPassword7!".to_owned(),
        "x".to_owned(),
        "q7".to_owned(),
        "a%40b%3Ac".to_owned(),
        format!("gsk_{}|InventedTail7", m.text(LETTERS, 52)),
        format!("sk-{}|InventedTail9", m.text(LETTERS, 48)),
        embedded,
    ];
    for password in passwords {
        for user in [
            "",
            "bob",
            "synthetic-long-username-for-this-regression-that-exceeds-sixty-four-characters",
        ] {
            for scheme in ["https", "redis", "postgresql"] {
                let input =
                    format!("{scheme}://{user}:{password}@host.example:6379/db?mode=read#end");
                let out = r.scrub_text(&input, false).text;
                let hidden = out
                    .strip_prefix(&format!("{scheme}://{user}:"))
                    .and_then(|s| s.strip_suffix("@host.example:6379/db?mode=read#end"))
                    .expect("URL structure must stay intact");
                assert!(
                    hidden.starts_with("[REDACTED:url_credentials:") && hidden.ends_with(']'),
                    "{scheme}, username length {}",
                    user.len()
                );
                assert!(!hidden.contains('|'));
                if password.len() > 10 {
                    assert!(!out.contains(&password));
                }
                let expected = out;
                let raw = serde_json::json!({"output": input}).to_string();
                let out = r.scrub_json_str(&raw, false).unwrap().text;
                let value: serde_json::Value = serde_json::from_str(&out).unwrap();
                assert_eq!(value["output"].as_str().unwrap(), expected);
            }
        }
    }
    for ordinary in [
        "https://host.example:8080/path",
        "https://user@host.example/",
        "https://host.example/?next=:ordinary@example",
        "https://host.example/#:ordinary@example",
    ] {
        assert_eq!(r.scrub_text(ordinary, false).text, ordinary);
    }
}

#[test]
fn named_base64_secrets_are_hidden_while_image_data_stays_whole() {
    let r = redactor().unwrap();
    let mut m = Made(107);
    let alphabet = [LETTERS, "01+/"].concat();
    for (start, length) in [("AIza", 35), ("ABSK", 120), ("1//0", 40)] {
        let value = format!(
            "{}/{}{}/{}",
            m.text(&alphabet, 400),
            start,
            m.text(LETTERS, length),
            m.text(&alphabet, 400)
        );
        let picture = format!("data:image/png;base64,{value}==");
        assert_eq!(r.scrub_text(&picture, false).text, picture);
        for input in [
            format!("PASSWORD={value}"),
            format!("SECRET_KEY={value}"),
            format!("{{\"api_key\":\"{value}\"}}"),
            format!("Authorization: Bearer {value}"),
        ] {
            let out = r.scrub_text(&input, false).text;
            assert!(!out.contains(&value[100..140]), "{start}");
            assert!(
                !out.contains(&value[value.len() - 140..value.len() - 100]),
                "{start}"
            );
            let raw = serde_json::json!({"output": input}).to_string();
            let out = r.scrub_json_str(&raw, false).unwrap().text;
            serde_json::from_str::<serde_json::Value>(&out).unwrap();
            assert!(!out.contains(&value[100..140]), "raw: {start}");
        }
    }
}

#[test]
fn a_long_key_does_not_get_a_base64_exemption_from_length_alone() {
    let r = redactor().unwrap();
    let mut m = Made(109);
    for (start, join) in [("sk-", "-"), ("ABSK", "/")] {
        let secret = format!("{start}{}", m.text(LETTERS, 600));
        let text = format!("ordinaryprefix{join}{secret}");
        let hidden = r.scrub_text(&text, false).text;
        assert!(!hidden.contains(&secret[100..140]), "{start}");
    }
}

#[test]
fn encoded_key_and_client_secret_prefilters_accept_the_rule_spellings() {
    let r = redactor().unwrap();
    let mut m = Made(113);
    for slashes in ["%2F%2F", "%2f%2f", "%2F%2f", "%2f%2F"] {
        let tail = m.text(LETTERS, 60);
        let input = format!("returned 1{slashes}0{tail}");
        assert!(
            !r.scrub_text(&input, false).text.contains(&tail),
            "{slashes}"
        );
        let raw = serde_json::json!({"output": input}).to_string();
        assert!(!r.scrub_json_str(&raw, false).unwrap().text.contains(&tail));
    }
    for option in ["--client-secret", "--CLIENT-SECRET", "--Client-Secret"] {
        let secret = m.text(LETTERS, 48);
        let input = format!("tool {option} {secret}");
        assert!(
            !r.scrub_text(&input, false).text.contains(&secret),
            "{option}"
        );
    }
}

#[test]
fn an_older_key_rule_cannot_leave_a_named_secret_tail_visible() {
    let r = redactor().unwrap();
    let mut m = Made(127);
    for (prefix, length) in [("sk-", 48), ("ghp_", 36), ("AIza", 35), ("ABSK", 120)] {
        for separator in ["|", "!", "@", "$"] {
            let tail = m.text(LETTERS, 28);
            let secret = format!("{prefix}{}{separator}{tail}", m.text(LETTERS, length));
            for input in [
                format!("PASSWORD={secret}"),
                format!("{{\"api_key\":\"{secret}\"}}"),
                format!("MY_TOKEN={secret}"),
            ] {
                let out = r.scrub_text(&input, false).text;
                assert!(!out.contains(&tail), "{prefix} {separator}");
                let raw = serde_json::json!({"output": input}).to_string();
                let out = r.scrub_json_str(&raw, false).unwrap().text;
                serde_json::from_str::<serde_json::Value>(&out).unwrap();
                assert!(!out.contains(&tail), "raw: {prefix} {separator}");
            }
        }
    }
}
