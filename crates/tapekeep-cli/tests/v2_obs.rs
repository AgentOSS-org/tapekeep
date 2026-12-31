#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::{Command, Output};
    use std::thread;

    struct Reply(u16, Value);
    struct Request {
        route: String,
        body: Value,
        token: String,
    }

    fn saved(dir: &std::path::Path, url: &str, credentials: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            format!(
                r#"
client_id = "cli_stub"
host_label = "test"
namespace = "local"
server_url = "{url}"
capture_all_repos = false
allowed_repos = []
{credentials}
"#
            ),
        )
        .unwrap();
    }

    fn run(args: &[&str], replies: Vec<Reply>, code: i32) -> (Output, Vec<Request>) {
        let result = configured(args, replies, code, |_, dir, url| {
            saved(
                dir,
                url,
                "token = 'tk_ing_saved'\nread_token = 'tk_rd_saved'",
            );
        });
        for req in &result.1 {
            let read = req.route.starts_with("GET ")
                || req.route == "POST /v1/sql"
                || req.route.starts_with("POST /v1/signals/");
            let expected = if read { "tk_rd_saved" } else { "tk_ing_saved" };
            assert_eq!(req.token, expected, "{}", req.route);
        }
        result
    }

    fn configured(
        args: &[&str],
        replies: Vec<Reply>,
        code: i32,
        configure: impl FnOnce(&mut Command, &std::path::Path, &str),
    ) -> (Output, Vec<Request>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let count = replies.len();
        let serve = thread::spawn(move || {
            let mut requests = vec![];
            for Reply(status, reply) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let route = line.split_once(" HTTP/").unwrap().0.to_string();
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
                }
                let headers = headers.to_ascii_lowercase();
                let token = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("authorization: bearer "))
                    .unwrap()
                    .to_owned();
                assert!(headers.contains("x-tapekeep-protocol: 1\r\n"));
                let size = headers
                    .lines()
                    .find_map(|s| s.strip_prefix("content-length: "))
                    .map(|v| v.parse().unwrap())
                    .unwrap_or(0);
                let mut bytes = vec![0; size];
                reader.read_exact(&mut bytes).unwrap();
                let body = if size == 0 {
                    Value::Null
                } else {
                    serde_json::from_slice(&bytes).unwrap()
                };
                requests.push(Request { route, body, token });
                let response = serde_json::to_vec(&reply).unwrap();
                write!(stream, "HTTP/1.1 {status} Reply\r\nX-Tapekeep-Protocol: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", response.len()).unwrap();
                stream.write_all(&response).unwrap();
            }
            requests
        });
        let home = tempfile::tempdir().unwrap();
        let mut cli = Command::new(env!("CARGO_BIN_EXE_tapekeep"));
        let dir = home.path().join("config");
        let url = format!("http://{addr}");
        cli.env("HOME", home.path())
            .env_remove("TAPEKEEP_TOKEN")
            .env_remove("TAPEKEEP_READ_TOKEN")
            .arg("--config-dir")
            .arg(&dir)
            .arg("--state-dir")
            .arg(home.path().join("state"))
            .arg("--url")
            .arg(&url);
        configure(&mut cli, &dir, &url);
        let out = cli.args(args).output().unwrap();
        // Release accept even when the CLI rejects its arguments.
        drop(TcpStream::connect(addr));
        let requests = serve.join().unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        assert_eq!(requests.len(), count, "{out:?}");
        (out, requests)
    }

    fn stdout(out: Output) -> String {
        String::from_utf8(out.stdout).unwrap()
    }

    fn json_call(args: &[&str], path: &str, response: Value) -> Value {
        let expected = response.clone();
        let status = if path.starts_with("POST") { 201 } else { 200 };
        let (out, requests) = run(
            &[args, &["--json"]].concat(),
            vec![Reply(status, response)],
            0,
        );
        assert_eq!(requests[0].route, path);
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            expected
        );
        requests.into_iter().next().unwrap().body
    }

    #[test]
    fn sql_table_csv_and_json() {
        let query = "SELECT title, event_count FROM v_traces";
        let response = json!({"columns":["title","event_count"],"rows":[["世界",5],["a,\"b\"\nc",null]],
            "elapsed_ms":2.1,"row_count":2,"backend":"sqlite","truncated":false});
        let body = json_call(&["sql", query], "POST /v1/sql", response.clone());
        assert_eq!(body, json!({"sql":query,"limit":200}));
        let (out, _) = run(
            &["sql", query, "--format", "json"],
            vec![Reply(200, response.clone())],
            0,
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            response
        );
        let (out, _) = run(&["sql", query], vec![Reply(200, response.clone())], 0);
        let shown = stdout(out);
        assert!(shown.contains("title    event_count\n"), "{shown}");
        assert!(shown.contains("世界     5\n"), "{shown}");
        let (out, requests) = run(
            &["sql", query, "--format", "csv", "--limit", "7"],
            vec![Reply(200, response)],
            0,
        );
        assert_eq!(requests[0].body["limit"], 7);
        assert_eq!(
            stdout(out),
            "title,event_count\r\n世界,5\r\n\"a,\"\"b\"\"\nc\",\r\n"
        );
    }

    #[test]
    fn signals_hit_filters_and_dry_run() {
        let rules = json!([{"name":"retry-loop","hits_24h":3,"enabled":true}]);
        json_call(&["signals"], "GET /v1/signals", rules.clone());
        let (out, _) = run(&["signals", "list"], vec![Reply(200, rules)], 0);
        assert!(stdout(out).contains("retry-loop"));
        json_call(
            &["signals", "hits"],
            "GET /v1/signals/hits?limit=20",
            json!([]),
        );
        json_call(
            &[
                "signals",
                "hits",
                "--signal",
                "a & b",
                "--session",
                "s+1",
                "--limit",
                "3",
            ],
            "GET /v1/signals/hits?signal=a+%26+b&session=s%2B1&limit=3",
            json!([{"reason":"retry"}]),
        );
        let test = json!({"signal_id":"sig_3","matched_count":1,"sessions_scanned":8,
            "matches":[{"session_uid":"ses_1","reason":"three retries"}]});
        json_call(
            &["signals", "test", "sig_3"],
            "POST /v1/signals/sig_3/test",
            test.clone(),
        );
        let (out, requests) = run(
            &["signals", "test", "retry-loop"],
            vec![Reply(200, test)],
            0,
        );
        assert_eq!(requests[0].route, "POST /v1/signals/retry-loop/test");
        let text = stdout(out);
        assert!(text.contains("8 sessions scanned") && text.contains("three retries"));
    }

    #[test]
    fn a_backfill_says_what_it_scanned_and_added() {
        let done = json!({"sessions_scanned":1685,"rules_evaluated":5,"hits_added":42,
            "costs_estimated":914,"prices_as_of":"2026-12-22"});
        let asked = json_call(
            &["signals", "backfill"],
            "POST /v1/signals/backfill",
            done.clone(),
        );
        assert_eq!(asked, json!({"limit":2000,"include_costs":true}));
        let (out, _) = run(&["signals", "backfill"], vec![Reply(200, done)], 0);
        assert_eq!(
            stdout(out),
            "Scanned 1,685 traces across 5 rules: 42 new signal hits, 914 trace costs estimated (API list prices as of 2026-12-22).\n"
        );
        let args = [
            "signals",
            "backfill",
            "--rule",
            "retry-loop",
            "--limit",
            "5000",
            "--no-costs",
        ];
        let one = json!({"sessions_scanned":1,"rules_evaluated":1,"hits_added":1,
            "costs_estimated":0,"prices_as_of":"2026-12-22"});
        let (out, requests) = run(&args, vec![Reply(200, one)], 0);
        assert_eq!(
            requests[0].body,
            json!({"rule_id":"retry-loop","limit":5000,"include_costs":false})
        );
        assert_eq!(
            stdout(out),
            "Scanned 1 trace across 1 rule: 1 new signal hit.\n"
        );
        for limit in ["0", "5001"] {
            run(&["signals", "backfill", "--limit", limit], vec![], 2);
        }
        let busy = json!({"error":{"code":"E_CONFLICT","message":"a backfill is running already",
            "hint":"Wait."}});
        let (out, _) = run(&["signals", "backfill"], vec![Reply(409, busy)], 5);
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(said.contains("a backfill is running already"), "{said}");
    }

    #[test]
    fn scores_use_human_source_and_optional_span() {
        let body = json_call(
            &[
                "score",
                "ses_x",
                "--span",
                "evt_y",
                "--name",
                "quality",
                "--value",
                "-0.5",
                "--label",
                "bad",
                "--comment",
                "look again",
            ],
            "POST /v1/scores",
            json!({"score_uid":"scr_x"}),
        );
        assert_eq!(
            body,
            json!({"session_uid":"ses_x","event_uid":"evt_y","source":"human","name":"quality",
            "value_num":-0.5,"label":"bad","comment":"look again"})
        );
        let body = json_call(
            &["score", "ses_x", "--name", "manual", "--label", "ok"],
            "POST /v1/scores",
            json!({"label":"ok"}),
        );
        assert!(body["value_num"].is_null() && body["event_uid"].is_null());
    }

    #[test]
    fn dataset_promotes_a_trace_without_copying_input() {
        json_call(&["dataset"], "GET /v1/datasets", json!([]));
        json_call(&["dataset", "list"], "GET /v1/datasets", json!([]));
        let body = json_call(
            &["dataset", "create", "a b", "--description", "suite"],
            "POST /v1/datasets",
            json!({"dataset_id":"ds_1"}),
        );
        assert_eq!(body, json!({"name":"a b","description":"suite"}));
        let body = json_call(
            &[
                "dataset",
                "add",
                "a b",
                "--from-trace",
                "ses_1",
                "--span",
                "evt_1",
                "--title",
                "x",
            ],
            "POST /v1/datasets/a%20b/items",
            json!({"item_uid":"i"}),
        );
        assert_eq!(
            body,
            json!({"source_session_uid":"ses_1","source_event_uid":"evt_1","title":"x"})
        );
        json_call(
            &["dataset", "items", "ds_1"],
            "GET /v1/datasets/ds_1/items?limit=200",
            json!([]),
        );
    }

    fn case(id: &str, expected: Value) -> Value {
        let mut item = json!({"item_uid":id,"title":"one","dataset_id":"ds_1","input_json":{"q":"q"},
            "metadata_json":{"a":2},"source_session_uid":"ses_1"});
        item["expected_json"] = expected;
        item
    }

    fn summary(id: &str, rate: f64, ms: i64, cost: f64) -> Value {
        json!({"run_uid":id,"pass_rate":rate,"p95_ms":ms,"total_cost_usd":cost})
    }

    fn comparison() -> Value {
        json!({"baseline":summary("r1", 0.25, 160, 0.12), "candidate":summary("r2", 0.5, 100, 0.10),
            "pass_rate_delta":0.25,"p95_ms_delta":-60,"cost_usd_delta":-0.02,
            "cases":[{"status":"improved"},{"status":"improved"},{"status":"regressed"},{"status":"new"}]})
    }

    #[test]
    fn compare_shows_deltas_and_only_changed_outcomes() {
        json_call(
            &["eval", "compare", "r1", "r2"],
            "GET /v1/evals/compare?baseline=r1&candidate=r2",
            comparison(),
        );
        let (out, _) = run(
            &["eval", "compare", "r1", "r2"],
            vec![Reply(200, comparison())],
            0,
        );
        let text = stdout(out);
        for want in [
            "Baseline",
            "Candidate",
            "25.00%",
            "50.00%",
            "+25.00 pp",
            "-60",
            "-0.020000",
            "2 improved, 1 regressed",
        ] {
            assert!(text.contains(want), "{text}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_sends_only_the_five_case_fields_and_saves_before_gating() {
        let items = json!([
            case("a", json!({"contains":"one"})),
            case("b", json!({"equals":false}))
        ]);
        let detail = json!({"run":summary("r2", 0.5, 10, 0.0),"results":[]});
        let (out, req) = run(
            &[
                "eval",
                "run",
                "a b",
                "--cmd",
                "cat",
                "--name",
                "ci",
                "--model",
                "mini",
                "--git-sha",
                "abc",
                "--baseline",
                "r1",
                "--fail-below",
                "0.8",
                "--json",
            ],
            vec![
                Reply(200, items),
                Reply(201, detail),
                Reply(200, comparison()),
            ],
            1,
        );
        assert_eq!(req[0].route, "GET /v1/datasets/a%20b/items?limit=200");
        assert_eq!(req[1].route, "POST /v1/evals/runs");
        assert_eq!(
            req[2].route,
            "GET /v1/evals/compare?baseline=r1&candidate=r2"
        );
        let body = &req[1].body;
        assert_eq!(body["name"], "ci");
        assert_eq!(body["git_sha"], "abc");
        assert_eq!(body["baseline_run_uid"], "r1");
        assert_eq!(body["model"], "mini");
        assert_eq!(body["dataset"], "a b");
        let results = &body["results"];
        assert_eq!(
            results[0]["output_json"],
            json!({"title":"one","item_uid":"a","input":{"q":"q"},"metadata":{"a":2},"expected":{"contains":"one"}})
        );
        assert_eq!(results[0]["passed"], true);
        assert_eq!(results[1]["passed"], false);
        assert!(results[0]["latency_ms"].is_u64());
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap()["comparison"],
            comparison()
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"]["code"],
            "E_EVAL_THRESHOLD"
        );
    }

    #[cfg(unix)]
    fn run_one(command: &str, expected: Value, rate: f64) -> Value {
        let detail = json!({"run":summary("r1", rate, 90, 0.1), "results":[]});
        let (_, mut requests) = run(
            &[
                "eval",
                "run",
                "ds",
                "--cmd",
                command,
                "--timeout-secs",
                "1",
                "--fail-below",
                &rate.to_string(),
            ],
            vec![Reply(200, json!([case("i", expected)])), Reply(201, detail)],
            0,
        );
        requests[1].body["results"][0].take()
    }

    #[cfg(unix)]
    #[test]
    fn structured_output_stderr_and_expected_exit_code() {
        let item = run_one(
            r#"echo '{"output":{"words":"ok"},"score":0.8,"passed":true,"cost_usd":0.007}'"#,
            json!({}),
            1.0,
        );
        assert_eq!(item["passed"], true);
        assert_eq!(item["output_json"], json!({"words":"ok"}));
        assert_eq!(item["score_num"], 0.8);
        assert_eq!(item["cost_usd"], 0.007);
        let item = run_one(
            "echo 'all good'; echo 'warning' >&2; exit 7",
            json!({"contains":"good","exit_code":7}),
            1.0,
        );
        assert_eq!(item["passed"], true);
        assert_eq!(item["error_text"], "warning");
        let item = run_one("exit 9", json!({}), 0.0);
        assert_eq!(item["passed"], false);
        assert_eq!(item["error_text"], "exit code 9");
    }

    #[cfg(unix)]
    #[test]
    fn timeout_and_excess_output_become_failed_cases() {
        let item = run_one("cat >/dev/null; while :; do :; done", json!({}), 0.0);
        assert_eq!(item["passed"], false);
        assert!(item["error_text"].as_str().unwrap().contains("timed out"));
        let item = run_one("yes text", json!({}), 0.0);
        assert_eq!(item["passed"], false);
        assert!(item["error_text"].as_str().unwrap().contains("256 KiB"));
    }

    fn page(start: usize) -> Value {
        Value::Array(
            (start..start + 200)
                .map(|n| case(&format!("i {n}+"), json!({})))
                .collect(),
        )
    }

    #[test]
    fn dataset_items_follow_encoded_cursors() {
        let (out, requests) = run(
            &["dataset", "items", "ds", "--json"],
            vec![
                Reply(200, page(0)),
                Reply(200, json!([case("last", json!({}))])),
            ],
            0,
        );
        assert_eq!(
            requests[1].route,
            "GET /v1/datasets/ds/items?limit=200&after=i+199%2B"
        );
        let items: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(items.len(), 201);
        assert_eq!(items[200]["item_uid"], "last");
    }

    #[cfg(unix)]
    #[test]
    fn eval_combines_all_pages_before_one_atomic_submission() {
        let detail = json!({"run":summary("r2",1.0,9,0.0),"results":[]});
        let (_, requests) = run(
            &["eval", "run", "ds", "--cmd", "exit 0", "--fail-below", "1"],
            vec![
                Reply(200, page(0)),
                Reply(200, json!([case("last", json!({}))])),
                Reply(201, detail),
            ],
            0,
        );
        assert_eq!(
            requests[1].route,
            "GET /v1/datasets/ds/items?limit=200&after=i+199%2B"
        );
        assert_eq!(requests[2].route, "POST /v1/evals/runs");
        let results = requests[2].body["results"].as_array().unwrap();
        assert_eq!(results.len(), 201);
        assert_eq!(results[200]["item_uid"], "last");
    }

    #[test]
    fn never_gates_on_a_repeated_empty_or_oversized_dataset() {
        let args = ["eval", "run", "ds", "--cmd", "unused", "--fail-below", "1"];
        let (out, _) = run(&args, vec![Reply(200, page(0)), Reply(200, page(0))], 2);
        assert!(String::from_utf8_lossy(&out.stderr).contains("repeated a dataset item"));
        run(&args, vec![Reply(200, json!([]))], 2);
        let mut replies = (0..25)
            .map(|n| Reply(200, page(n * 200)))
            .collect::<Vec<_>>();
        replies.push(Reply(200, json!([case("over", json!({}))])));
        let (out, _) = run(&args, replies, 2);
        assert!(String::from_utf8_lossy(&out.stderr).contains("5,000"));
    }

    #[cfg(unix)]
    #[test]
    fn ci_credentials_are_scoped_and_not_inherited_by_the_command() {
        let detail = json!({"run":summary("r2",1.0,5,0.0),"results":[]});
        let cmd = r#"test -z "$TAPEKEEP_TOKEN$TAPEKEEP_READ_TOKEN""#;
        let (_, requests) = configured(
            &["eval", "run", "ds", "--cmd", cmd, "--baseline", "r1"],
            vec![
                Reply(200, json!([case("i", json!({}))])),
                Reply(201, detail),
                Reply(200, comparison()),
            ],
            0,
            |cli, _, _| {
                cli.env("TAPEKEEP_TOKEN", "tk_ing_ci")
                    .env("TAPEKEEP_READ_TOKEN", "tk_rd_ci");
            },
        );
        assert_eq!(requests[0].token, "tk_rd_ci");
        assert_eq!(requests[1].token, "tk_ing_ci");
        assert_eq!(requests[2].token, "tk_rd_ci");
        assert_eq!(requests[1].body["results"][0]["passed"], true);
    }

    #[test]
    fn writes_work_with_ingest_only_and_cannot_reuse_a_foreign_token() {
        let args = ["dataset", "create", "demo"];
        let (_, requests) = configured(
            &args,
            vec![Reply(201, json!({"name":"demo"}))],
            0,
            |_, dir, url| saved(dir, url, "token = 'tk_ing_only'"),
        );
        assert_eq!(requests[0].token, "tk_ing_only");
        configured(&args, vec![], 3, |_, dir, url| {
            saved(dir, url, "read_token = 'tk_rd_only'")
        });
        configured(&args, vec![], 3, |_, dir, _| {
            saved(dir, "https://elsewhere.example", "token = 'tk_ing_old'")
        });
        let (_, requests) = configured(
            &args,
            vec![Reply(201, json!({"name":"demo"}))],
            0,
            |cli, dir, url| {
                saved(dir, url, "token = 'tk_ing_saved'");
                cli.env("TAPEKEEP_TOKEN", "tk_adm_explicit");
            },
        );
        assert_eq!(requests[0].token, "tk_adm_explicit");
    }

    #[cfg(unix)]
    #[test]
    fn secret_scrubbing_covers_stdout_stderr_and_human_feedback() {
        let key = format!("sk-ant-api03-{}", "z".repeat(26));
        let command = format!("echo {key}; echo {key} >&2; test -z \"$TAPEKEEP_TOKEN\"");
        let result = run_one(&command, json!({"contains":key}), 1.0);
        assert_eq!(result["passed"], true);
        assert!(!result.to_string().contains(&key));
        let body = json_call(
            &[
                "score",
                "ses_x",
                "--name",
                "quality",
                "--label",
                "good",
                "--comment",
                &key,
            ],
            "POST /v1/scores",
            json!({"score_uid":"scr_2"}),
        );
        assert!(!body.to_string().contains(&key));
    }

    #[test]
    fn rejected_tokens_suggest_renewing_the_correct_credential() {
        for (args, expected) in [
            (vec!["sql", "select 1", "--json"], "login --read-token"),
            (vec!["dataset", "create", "demo", "--json"], "login --token"),
        ] {
            let (out, _) = run(&args, vec![Reply(401, json!({}))], 3);
            assert!(out.stdout.is_empty());
            let error = serde_json::from_slice::<Value>(&out.stderr).unwrap();
            assert!(error["error"]["hint"].as_str().unwrap().contains(expected));
        }
    }

    #[test]
    fn errors_keep_stdout_clean_and_invalid_thresholds_do_not_run() {
        for threshold in ["-0.5", "1.1", "NaN"] {
            let (out, _) = run(
                &[
                    "eval",
                    "run",
                    "ds",
                    "--cmd",
                    "false",
                    "--fail-below",
                    threshold,
                    "--json",
                ],
                vec![],
                2,
            );
            assert!(out.stdout.is_empty());
        }
        let (out, _) = run(
            &["sql", "select 1", "--json"],
            vec![Reply(403, json!({}))],
            3,
        );
        assert!(out.stdout.is_empty());
        assert!(serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"].is_object());
    }
}
