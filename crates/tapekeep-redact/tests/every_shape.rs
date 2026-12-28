#![allow(clippy::unwrap_used)]

use std::sync::LazyLock;

use tapekeep_redact::{RedactionPolicy, Redactor};

static REDACTOR: LazyLock<Redactor> =
    LazyLock::new(|| Redactor::compile(&RedactionPolicy::default(), [7u8; 32]).unwrap());

// why: too plain for the rules that look for random letters, so only the rule under test can hide it
const PLAIN: &str = "made-up-value-0001";
const RANDOM: &str = "aB3dE5gH7jK9mN1pQ2rS4tU6vW8xY0zC";

// why: written out here a second time, so that a name lost from the rules is noticed
const NAMES: [&str; 29] = [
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
    "account_key",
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
fn a_secret_in_quotes_is_hidden_up_to_the_closing_quote() {
    for shape in [
        "DB_PASSWORD=\"{}\"",
        "SSH_PASSPHRASE='{}'",
        "export DB_PASSWORD=\"{}\" && ./run",
        "password: \"{}\"",
        "password = '{}'",
        "don't run PASSWORD='{}' here",
        "MY_SECRET=\"{}\"",
        "a\\nMY_TOKEN='{}'",
        "docker run -e \"X=1\" -e DB_PASSWORD=\"{}\" image",
        "{\\\"cmd\\\":\\\"DB_PASSWORD='{}'\\\"}",
        "{\\\"cmd\\\":\\\"DB_PASSWORD=\\\\\\\"{}\\\\\\\"\\\"}",
        "cut off: DB_PASSWORD=\\\"{}\\\", \\\"next\\\"",
        "os.environ[\"DB_PASSWORD\"] = \"{}\"",
        "os.environ['MY_TOKEN'] = '{}'",
        "set -gx DB_PASSWORD \"{}\"",
        "setx DB_PASSWORD \"{}\"",
        concat!("curl -", "u 'bob:{}' https://a.example"),
        concat!("curl --", "user=\"bob:{}\""),
        "mysql -u root -p'{}' db",
        "mysqldump -p\"{}\"",
        "sshpass -p \"{}\" ssh user@host",
        "sshpass -p'{}' ssh user@host",
        "tool --password \"{}\"",
        "tool --passwd '{}'",
        "tool --passphrase \"{}\"",
        "tool --password \\\n  \"{}\"",
        "[\"tool\",\"--password\",\"{}\"]",
        "cut before its end: DB_PASSWORD=\"{}",
    ] {
        for value in [
            "correct horse battery staple",
            "my long pass phrase 2026",
            "a, b; c `d` e",
            ".starts, with a dot",
        ] {
            assert_hidden(shape, value);
        }
        assert_hidden(shape, PLAIN);
    }
    for (text, rest) in [
        (r#"DB_PASSWORD="say \"hello\" to them" next"#, "\" next"),
        (r#"DB_PASSWORD="ends in a \\" next"#, "\" next"),
        (
            r#"{\"cmd\":\"DB_PASSWORD=\\\"say \\\\\\\"hello\\\\\\\" to\\\" next\"}"#,
            r#"\\\" next\"}"#,
        ),
        ("DB_PASSWORD='one two three' USER='bob'", "' USER='bob'"),
        ("DB_PASSWORD='one two three'\nUSER='bob'", "'\nUSER='bob'"),
    ] {
        let out = REDACTOR.scrub_text(text, false).text;
        let (_, after) = out.split_once("[REDACTED:env_secret:").unwrap();
        assert_eq!(after.split_once(']').unwrap().1, rest, "{text} -> {out}");
    }
}

#[test]
fn a_secret_without_quotes_goes_on_after_a_comma() {
    for shape in [
        "DB_PASSWORD={}",
        "DB_PASSWORD={}\nUSER=bob",
        "export DB_PASSWORD={} && ./run",
        "docker run -e DB_PASSWORD={} image",
        "password: {}",
        "db:\n  password: {}\n  user: bob",
        "password={}\r\nuser=bob",
        "MY_SECRET={}",
        "{\\\"cmd\\\":\\\"DB_PASSWORD={}\\\"}",
        "a\\nDB_PASSWORD={}\\nUSER=bob",
    ] {
        for value in [
            "p@ss,w0rdXYZ123456",
            "p,q,r,s,t,u,v",
            "long-enough,p@ss,w0rd==",
            "p@ss'w0rdXYZ123456",
            r"p@ss\,w0rdXYZ123456",
        ] {
            assert_hidden(shape, value);
        }
    }
    for shape in ["DB_PASSWORD={}", "db:\n  password: {}\n"] {
        assert_hidden(shape, "p@ss;w0rdXYZ123456");
    }
    for (text, wanted) in [
        ("PASSWORD=made-up-0001,user=bob", ",user=bob"),
        (
            "Server=x;Password=made-up-0001;Database=foo",
            ";Database=foo",
        ),
        ("PASSWORD=made-up-0001, and more", ", and more"),
        ("PASSWORD=made-up-0001;npm start", ";npm start"),
        (
            "{\"a\":\"PASSWORD=made-up-0001\",\"b\":\"c\"}",
            "\",\"b\":\"c\"}",
        ),
    ] {
        let out = REDACTOR.scrub_text(text, false).text;
        assert!(out.ends_with(&format!("]{wanted}")), "{text} -> {out}");
    }
}

#[test]
fn text_beside_the_name_of_a_secret_stays() {
    for text in [
        "let url = \"/x?password=\" + encode(pw) + \"&user=\" + user;",
        "\"SELECT 1 WHERE password='\" + pw + \"' AND user='\" + user + \"'\"",
        "'password='.$pw.'&user='.$user",
        "print(\"password=\", pw, \"user=\", user)",
        "if password == \"\" { return Err(\"no password was given\") }",
        "password=\"\"; echo \"a long line of text\"",
        "DB_PASSWORD=\"$(op read op://vault/db/password)\"",
        "DB_TOKEN=\"${CI_JOB_TOKEN}\"",
        "password: \"{{ vault_db_password }}\"",
        "password: \"${{ secrets.DB_PASSWORD }}\"",
        "f(password=pw,user,host,port)",
        "function({password:e},t,n,r,o){return e}",
        "password = input(\"Enter it: \")",
        "password: string; name: string; email: string",
        "x['password'] = ask('Password: ')\nwhile not x['confirm']:\n    x['confirm'] = ask('Again: ')",
        "fn from(key: &str, password: Ref<'_>) -> Result<Self>",
        "the password: it is not \"in this line\"",
        "tapekeepd init --handle ops --password <password>",
        "tool --password [PASSWORD]",
        "tool --password --help",
        "tool --password $DB_PASS",
        "tool --password \"$(op read op://vault/db/password)\"",
        "sshpass -p \"$SSH_PASS\" ssh user@host",
        "sshpass -p $SSH_PASS ssh user@host",
        "let cmd = \"tool --password \" + pw;",
    ] {
        assert_eq!(REDACTOR.scrub_text(text, false).text, text);
        let json = serde_json::json!({ "a": text, "b": "it's here" }).to_string();
        assert_eq!(REDACTOR.scrub_json_str(&json, false).unwrap().text, json);
    }
    let json = r#"{"PASSWORD=":"PASSWORD=","b":"PASSWORD='","c":"it's a long text"}"#;
    assert_eq!(REDACTOR.scrub_json_str(json, false).unwrap().text, json);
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
        "sshpass -p {} ssh user@host",
        "sshpass -p{} ssh user@host",
        "tool --password {}",
        "tool --passwd {}",
        "tool --passphrase {}",
        "tool --password \\\n  {}",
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

#[test]
fn a_secret_after_a_space_or_a_short_option_is_hidden() {
    for shape in [
        "tool --token {}",
        "tool --token={}",
        "tool --token \\\n  {}",
        "tool --auth-token {}",
        "tool --access-token '{}'",
        "tool --secret {}",
        "tool --secret-key \"{}\"",
        "[\"tool\",\"--token\",\"{}\"]",
        "docker login -u bob -p {} registry.example",
        "docker login -u bob -p '{}' registry.example",
        "docker login \\\n  -u bob \\\n  -p {} registry.example",
        "podman login -p={}",
        "redis-cli -h cache.example -a {} ping",
        "redis-cli -a \"{}\" ping",
        "http -a bob:{} x.example",
        "https POST x.example -a 'bob:{}'",
        "openssl rsa -passin pass:{}",
    ] {
        assert_hidden(shape, PLAIN);
    }
    for (shape, value) in [
        ("tool --api-key {}", "aB3dE5gH7jK9"),
        ("tool --api-key={}", "aB3dE5"),
        ("tool --password={}", "hunt3r"),
        ("tool --password='{}'", "s3cr3t!"),
        ("{\"password\":\"{}\"}", "hunt3r"),
        ("{\"db_password\": \"{}\"}", "hunter7"),
        ("Authorization: Bearer {}", "aB3dE5g"),
    ] {
        assert_hidden(shape, value);
    }
}

#[test]
fn a_password_named_pass_or_pwd_is_hidden() {
    for shape in [
        "DB_PASS={}",
        "export DB_PASS='{}'",
        "a\\nDB_PASS={}",
        "PASS={} ./run",
        "MYSQL_PWD={} mysql",
        "db_pass: {}",
        "db_pass = \"{}\"",
        "pass: \"{}\"",
        "Server=x;Uid=sa;Pwd={};",
        "{\"pass\":\"{}\"}",
        "{\"pwd\": \"{}\"}",
        "{'pass': '{}'}",
        "{\"smtp_pass\":\"{}\"}",
        "AccountName=a;AccountKey={};EndpointSuffix=x",
    ] {
        assert_hidden(shape, PLAIN);
        assert_hidden(shape, RANDOM);
    }
}

#[test]
fn a_secret_in_any_header_or_address_is_hidden() {
    for shape in [
        "Authorization: {}",
        "curl -H 'Authorization: {}' https://a.example",
        "Authorization: ApiKey {}",
        "Authorization: Digest response={}",
        "{\"Authorization\": \"{}\"}",
        "PRIVATE-TOKEN: {}",
        "curl -H 'PRIVATE-TOKEN: {}' https://a.example",
        "X-Vault-Token: hvs.{}",
        "X-Webhook-Secret: {}",
        "{\"X-Vault-Token\": \"hvs.{}\"}",
        "git clone https://{}@git.example/x.git",
        "git clone https://{}:x-oauth-basic@git.example/x.git",
        "otpauth://totp/x?secret={}",
        "otpauth://totp/x:bob?issuer=x&secret={}&digits=6",
        "postgres://app:Qx/{}@db.example/x",
        "postgres://app:Qx#{}@db.example/x",
        "redis://:Qx?{}@cache.example:6379",
    ] {
        assert_hidden(shape, RANDOM);
    }
}

#[test]
fn a_secret_in_a_file_or_a_query_is_hidden() {
    for shape in [
        "machine h.example login bob password {}",
        "machine h.example\n  login bob\n  password {}\n",
        "default login bob password {}",
        "password: |\n  {}\n",
        "a:\n  db_password: >-\n    {}\n  next: 1",
        "{\"out\": \"password: |\\n  {}\\n\"}",
        "CREATE USER x IDENTIFIED BY '{}'",
        "create user 'x'@'h' identified by '{}';",
        "ALTER USER x WITH PASSWORD '{}'",
        "alter role x with encrypted password '{}'",
    ] {
        assert_hidden(shape, PLAIN);
    }
    let text = "db:\n  password: |\n    first-0001\n\n    second-0002\n  user: bob";
    let out = REDACTOR.scrub_text(text, false).text;
    assert!(!out.contains("0001") && !out.contains("0002"), "{out}");
    assert!(out.ends_with("]\n  user: bob"), "{out}");
}

#[test]
fn an_age_key_and_a_telegram_token_are_hidden() {
    let age = ["AGE-SECRET-", "KEY-1", &RANDOM.repeat(2)[..58]].concat();
    let bot = ["123456789", ":AA", &RANDOM.repeat(2)[..33]].concat();
    for value in [&age, &bot] {
        for shape in ["{}", "the key is {} ok", "{\"a\":\"done\\n{}\"}"] {
            assert_hidden(shape, value);
        }
    }
    assert_hidden("https://api.telegram.example/bot{}/getMe", &bot);
}

#[test]
fn text_that_only_looks_like_one_of_these_secrets_stays() {
    for text in [
        "PWD=/home/alice/project",
        "PWD=/home/alice/project2 OLDPWD=/home/alice/old1",
        "PWD=\"/home/alice/my project2\"",
        "export PWD=$(pwd)",
        "PWD=${PWD%/*}/build2",
        "PWD=C:/Users/alice1",
        "{\"pwd\":\"/home/alice/project1\"}",
        "{\"pwd\": \"~/project1\", \"pass\": \"12 tests\"}",
        "def f():\n    pass  # todo: handle case2",
        "except ValueError: pass",
        "pass: 12, fail: 0, skip: 3",
        "PASS: gdb.base/watchpoint2.exp: continue to watchpoint hit2",
        "{\"pass\": \"succeeded\", \"pwd\": \"projects/app2\"}",
        "let first_pass = RenderPass2::new(&device);",
        "fn login(user: &str, pass: &str, pwd: String2)",
        "macro_rules! m { (pass=$pass:tt) => {} }",
        "BYPASS=enabled-for-admins2",
        "DB_PASS=$OTHER_PASS2",
        "DB_PASS=<password>",
        "db_pass: ${{ secrets.DB_PASS2 }}",
        "tool --token <TOKEN>",
        "tool --token $TOKEN",
        "tool --token $TOKEN2 --secret ${SECRET2} --secret-key \"$SECRET_KEY2\"",
        "tool --token [TOKEN2] --auth-token --verbose2",
        "tool --token {{token2}} --token \"{{ vault_token2 }}\"",
        "tool --token $(gh auth token2)",
        "use --token to authenticate and --secret for the second factor",
        "tool --token YOUR_TOKEN_HERE --secret your-client-secret",
        "docker build --secret id=npmrc2,src=.npmrc2 .",
        "kubectl get pods --token /var/run/secrets/token2",
        "let cmd = \"tool --token \" + token2_value;",
        "args([\"--token\", config2.token_value])",
        "tool --max-tokens 4096 --token-file /etc/app/token2",
        "tool --api-key --http2-only",
        "docker login -u bob -p $REGISTRY_PASS",
        "docker login -u bob -p \"$(cat pw.txt)\"",
        "docker login -u bob -p <password> registry2.example",
        "docker login -u bob --password-stdin && docker run -p 8080:80 image",
        "docker login -u bob; docker run -p 8080:8080 image",
        "redis-cli -h cache.example ping && ls -a /var/lib",
        "sent over http by rsync -a host1:/srv/data2 .",
        "Authorization: Bearer <token>",
        "Authorization: Bearer token",
        "Authorization: Basic base64(user1:pass2)",
        "Authorization: ApiKey <your-api-key2>",
        "\"Authorization\": f\"Bearer {token2}\"",
        "const authorization = headers2.get(\"authorization\");",
        "use Security::Authorization::{GetNamedSecurityInfo2};",
        "PRIVATE-TOKEN: <your_access_token>",
        "X-Vault-Token: $VAULT_TOKEN2",
        "github-token: ${{ secrets.GITHUB_TOKEN2 }}",
        "http://localhost:5173/@vite/client2",
        "https://my-long-organization-name@dev.azure.example/my-org/repo2",
        "https://unpkg.example/@scope/package-name@1.2.3/dist/index.js",
        "redis://localhost:6379/0?client=me@host2",
        "mongodb://a.example:27017,b.example:27017/db?appName=x@y",
        "password: |\n  <your password>\n",
        "password: |\nnext_key2: value",
        "default login password policy2",
        "CREATE USER x IDENTIFIED BY '<password>'",
        "rows are identified by 'user_id' in this table2",
        "ratio 1234567890:AAPL",
        "{\"password\":\"string\"}",
        "{\"password\":\"******\"}",
        "tool --password=true --passphrase=prompt --password=$PW2",
        "tool --api-key none, --token null, --password=none",
    ] {
        assert_eq!(REDACTOR.scrub_text(text, false).text, text);
        let json = serde_json::json!({ "a": text, "b": "it's here" }).to_string();
        assert_eq!(REDACTOR.scrub_json_str(&json, false).unwrap().text, json);
    }
}
