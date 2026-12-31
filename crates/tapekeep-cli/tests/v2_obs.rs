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
        let status = if path.starts_with("POST") && path != "POST /v1/signals/preview" {
            201
        } else {
            200
        };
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

    fn proposed() -> Value {
        json!({
            "proposal_id":"sigp_01", "name":"shell-errors", "severity":"high",
            "status":"pending", "proposed_by_actor":"alex", "proposed_by_source":"cli",
            "rule_json":{"kind":"event_match","tool_name":"bash","tool_status":"error"},
            "preview_matched_count":2,"preview_scanned_count":27,
            "rationale":"Check shell failures", "sample_session_uids":["ses_x"],
            "review_note":null, "created_signal_id":null
        })
    }

    #[test]
    fn typed_and_raw_rules_have_the_same_wire_format_for_preview_and_propose() {
        let cases: &[(&[&str], Value)] = &[
            (
                &[
                    "--kind",
                    "event_match",
                    "--event-kind",
                    "tool_call",
                    "--event-kind",
                    "tool_result",
                    "--tool",
                    "^(bash|shell)$",
                    "--tool-status",
                    "error",
                    "--pattern",
                    "(?i)denied",
                    "--min-matches",
                    "3",
                ],
                json!({"kind":"event_match","event_kinds":["tool_call","tool_result"],
                 "tool_name":"^(bash|shell)$","tool_status":"error","text_pattern":"(?i)denied","min_matches":3}),
            ),
            (
                &[
                    "--kind",
                    "trace_metric",
                    "--metric",
                    "cost_usd",
                    "--op",
                    "gt",
                    "--value",
                    "2.5",
                    "--repo-pattern",
                    "acme/",
                    "--harness",
                    "claude-code",
                ],
                json!({"kind":"trace_metric","metric":"cost_usd","op":"gt","value":2.5,
                 "repo_pattern":"acme/","harness":"claude-code"}),
            ),
            (
                &[
                    "--kind",
                    "trace_metric",
                    "--metric",
                    "primary_model",
                    "--op",
                    "eq",
                    "--value",
                    "123",
                ],
                json!({"kind":"trace_metric","metric":"primary_model","op":"eq","value":"123"}),
            ),
            (
                &[
                    "--kind",
                    "trace_metric",
                    "--metric",
                    "harness",
                    "--op",
                    "matches",
                    "--value",
                    "^codex$",
                ],
                json!({"kind":"trace_metric","metric":"harness","op":"matches","value":"^codex$"}),
            ),
            (
                &["--kind", "retry_loop", "--min-consecutive", "4"],
                json!({"kind":"retry_loop","min_consecutive":4}),
            ),
            (
                &[
                    "--kind",
                    "cache_thrash",
                    "--min-input-tokens",
                    "80000",
                    "--max-cache-ratio",
                    "0.2",
                ],
                json!({"kind":"cache_thrash","min_input_tokens":80000,"max_cache_ratio":0.2}),
            ),
            (
                &["--kind", "secret_in_prompt", "--min-redactions", "2"],
                json!({"kind":"secret_in_prompt","min_redactions":2}),
            ),
            (
                &["--kind", "scope_drift", "--paths", "auth/|db/"],
                json!({"kind":"scope_drift","paths":"auth/|db/"}),
            ),
            (
                &[
                    "--kind",
                    "latency_spike",
                    "--max-ttft-ms",
                    "5000",
                    "--max-duration-ms",
                    "60000",
                ],
                json!({"kind":"latency_spike","max_ttft_ms":5000,"max_duration_ms":60000}),
            ),
            (
                &[
                    "--rule-json",
                    r#"{"kind":"event_match","text_pattern":"(?i)failed"}"#,
                ],
                json!({"kind":"event_match","text_pattern":"(?i)failed"}),
            ),
        ];
        for &(flags, ref expected) in cases {
            let preview = json_call(
                &[&["signals", "preview"][..], flags].concat(),
                "POST /v1/signals/preview",
                json!({"sessions_scanned":10,"matched_count":0,"matches":[]}),
            );
            assert_eq!(
                preview,
                json!({"mode":"deterministic","rule_json":expected,"limit":200})
            );
            let proposal = json_call(
                &[
                    &[
                        "signals",
                        "propose",
                        "--name",
                        "check",
                        "--rationale",
                        "Often missed",
                    ][..],
                    flags,
                ]
                .concat(),
                "POST /v1/signals/proposals",
                proposed(),
            );
            assert_eq!(
                proposal,
                json!({"mode":"deterministic","rule_json":expected,"name":"check",
                "description":"","rationale":"Often missed","severity":"medium",
                "sample_session_uids":[],"proposed_by_source":"cli"})
            );
        }
    }

    #[test]
    fn preview_and_proposal_summaries_include_evidence_and_review_state() {
        let (out, reqs) = run(
            &["signals", "preview", "--kind", "retry_loop", "--limit", "9"],
            vec![Reply(
                200,
                json!({"sessions_scanned":9,"matched_count":1,"matches":[
                {"session_uid":"ses_x","event_uid":"ev_1","title":"Build","reason":"3 retries"}]}),
            )],
            0,
        );
        assert_eq!(
            reqs[0].body,
            json!({"mode":"deterministic","rule_json":{"kind":"retry_loop"},"limit":9})
        );
        let shown = stdout(out);
        for text in [
            "1 match in 9 sessions",
            "ses_x",
            "ev_1",
            "Build",
            "3 retries",
        ] {
            assert!(shown.contains(text), "{shown}");
        }
        let (out, reqs) = run(
            &[
                "signals",
                "propose",
                "--name",
                "shell-errors",
                "--description",
                "Review bash",
                "--severity",
                "high",
                "--rationale",
                "Check shell failures",
                "--sample",
                "ses_x",
                "ses_y",
                "--sample",
                "ses_z",
                "--kind",
                "event_match",
                "--tool",
                "bash",
                "--tool-status",
                "error",
            ],
            vec![Reply(201, proposed())],
            0,
        );
        assert_eq!(
            reqs[0].body,
            json!({"name":"shell-errors","description":"Review bash","severity":"high",
            "rationale":"Check shell failures","mode":"deterministic","rule_json":proposed()["rule_json"],
            "sample_session_uids":["ses_x","ses_y","ses_z"],"proposed_by_source":"cli"})
        );
        let shown = stdout(out);
        for text in [
            "shell-errors",
            "sigp_01",
            "2 of 27",
            "Pending",
            "tapekeep signals proposals",
        ] {
            assert!(shown.contains(text), "{shown}");
        }
        let list = json!({"proposals":[proposed()]});
        let (out, reqs) = run(&["signals", "proposals"], vec![Reply(200, list.clone())], 0);
        assert_eq!(
            reqs[0].route,
            "GET /v1/signals/proposals?status=pending&limit=50"
        );
        let shown = stdout(out);
        for text in [
            "sigp_01",
            "pending",
            "alex via cli",
            "Check shell failures",
            "event_match",
            "matched 2 of 27",
        ] {
            assert!(shown.contains(text), "{shown}");
        }
        json_call(
            &["signals", "proposals", "--limit", "17", "--status", "all"],
            "GET /v1/signals/proposals?status=all&limit=17",
            list,
        );
        let (out, _) = run(
            &["signals", "proposals", "--status", "dismissed"],
            vec![Reply(200, json!({"proposals":[]}))],
            0,
        );
        assert!(stdout(out).contains("No proposals"));
    }

    #[test]
    fn reviews_send_only_chosen_overrides_and_preserve_response_envelopes() {
        let mut proposal = proposed();
        proposal["status"] = "approved".into();
        proposal["created_signal_id"] = "sig_1".into();
        let approved = json!({"proposal":proposal,"signal":{"signal_id":"sig_1","name":"new-rule","enabled":false}});
        proposal["status"] = "dismissed".into();
        proposal["created_signal_id"] = Value::Null;
        let dismissed = json!({"proposal":proposal});
        for (verb, opts, expected, response) in [
            (
                "approve",
                vec![
                    "--name",
                    "new-rule",
                    "--description",
                    "Edited",
                    "--severity",
                    "info",
                    "--rule-json",
                    r#"{"kind":"retry_loop"}"#,
                    "--disabled",
                    "--note",
                    "Review later",
                ],
                json!({"name":"new-rule","description":"Edited","severity":"info","enabled":false,
                    "rule_json":{"kind":"retry_loop"},"review_note":"Review later"}),
                &approved,
            ),
            (
                "dismiss",
                vec!["--note", "Already covered"],
                json!({"review_note":"Already covered"}),
                &dismissed,
            ),
        ] {
            let (out, requests) = configured(
                &[&["--json", "signals", verb, "a/b ?"][..], &opts].concat(),
                vec![Reply(200, response.clone())],
                0,
                |cli, dir, url| {
                    saved(
                        dir,
                        url,
                        "token = 'tk_ing_saved'\nread_token = 'tk_rd_saved'",
                    );
                    cli.env("TAPEKEEP_READ_TOKEN", "tk_rd_ci")
                        .env("TAPEKEEP_TOKEN", "tk_adm_ci");
                },
            );
            assert!(out.stderr.is_empty());
            assert_eq!(
                serde_json::from_slice::<Value>(&out.stdout).unwrap(),
                *response
            );
            assert_eq!(
                requests[0].route,
                format!("POST /v1/signals/proposals/a%2Fb%20%3F/{verb}")
            );
            assert_eq!(requests[0].body, expected);
            assert_eq!(requests[0].token, "tk_adm_ci");
            let (out, requests) = configured(
                &["signals", verb, "sigp_01"],
                vec![Reply(200, response.clone())],
                0,
                |_, dir, url| {
                    saved(
                        dir,
                        url,
                        "token = 'tk_ing_saved'\nread_token = 'tk_adm_saved'",
                    )
                },
            );
            assert_eq!(requests[0].body, json!({}));
            assert_eq!(requests[0].token, "tk_adm_saved");
            let shown = stdout(out);
            assert!(shown.contains("sigp_01"), "{shown}");
            if verb == "approve" {
                assert!(
                    shown.contains("sig_1") && shown.contains("disabled"),
                    "{shown}"
                );
            } else {
                assert!(shown.contains("Dismissed"), "{shown}");
            }
        }
    }

    #[test]
    fn ingest_can_submit_rules_but_cannot_scan_sessions_or_list_proposals() {
        let ingest = |_: &mut Command, dir: &std::path::Path, url: &str| {
            saved(dir, url, "token = 'tk_ing_only'");
        };
        let mut proposal = proposed();
        proposal["preview_scanned_count"] = 0.into();
        proposal["preview_matched_count"] = 0.into();
        proposal["sample_session_uids"] = json!([]);
        for (args, status, reply) in [
            (
                vec!["signals", "preview", "--kind", "retry_loop"],
                200,
                json!({"sessions_scanned":0,"matched_count":0,"matches":[]}),
            ),
            (
                vec![
                    "signals",
                    "propose",
                    "--name",
                    "check",
                    "--rationale",
                    "New",
                    "--kind",
                    "retry_loop",
                    "--sample",
                    "ses_x",
                ],
                201,
                proposal,
            ),
        ] {
            let (out, requests) = configured(&args, vec![Reply(status, reply.clone())], 0, ingest);
            assert_eq!(requests[0].token, "tk_ing_only");
            let note = String::from_utf8(out.stderr).unwrap();
            assert!(
                note.contains("ingest token") && note.contains("TAPEKEEP_READ_TOKEN"),
                "{note}"
            );
            let (out, _) = run(&args, vec![Reply(status, reply.clone())], 0);
            assert!(
                out.stderr.is_empty(),
                "A reader may simply have no sessions"
            );
            let (out, _) = configured(
                &[args.as_slice(), &["--json"]].concat(),
                vec![Reply(status, reply.clone())],
                0,
                ingest,
            );
            assert!(out.stderr.is_empty());
            assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap(), reply);
        }
        let args = ["signals", "proposals", "--json"];
        let (out, _) = configured(&args, vec![], 3, ingest);
        let err = serde_json::from_slice::<Value>(&out.stderr).unwrap();
        assert!(out.stdout.is_empty());
        assert_eq!(err["error"]["code"], "E_AUTH_REQUIRED");
        assert!(
            err["error"]["hint"]
                .as_str()
                .unwrap()
                .contains("TAPEKEEP_READ_TOKEN")
        );
        let (out, _) = configured(&args, vec![], 3, |cli, dir, url| {
            saved(dir, url, "read_token = 'tk_rd_saved'");
            cli.env("TAPEKEEP_TOKEN", "tk_ing_explicit");
        });
        assert!(String::from_utf8_lossy(&out.stderr).contains("read token"));
        let (_, requests) = configured(
            &args,
            vec![Reply(200, json!({"proposals":[]}))],
            0,
            |cli, dir, url| {
                saved(dir, url, "token = 'tk_ing_only'");
                cli.env("TAPEKEEP_READ_TOKEN", "tk_rd_ci");
            },
        );
        assert_eq!(requests[0].token, "tk_rd_ci");
    }

    #[test]
    fn proposal_credentials_and_permission_hints_follow_the_operation() {
        for args in [
            vec!["signals", "preview", "--kind", "retry_loop", "--json"],
            vec!["signals", "proposals", "--json"],
            vec![
                "signals",
                "propose",
                "--name",
                "check",
                "--rationale",
                "New",
                "--kind",
                "cache_thrash",
                "--json",
            ],
        ] {
            let (_, requests) =
                configured(&args, vec![Reply(200, json!({}))], 0, |cli, dir, url| {
                    saved(dir, url, "read_token = 'tk_rd_saved'");
                    cli.env("TAPEKEEP_TOKEN", "tk_rd_override");
                });
            assert_eq!(requests[0].token, "tk_rd_override");
            let (_, requests) = configured(&args, vec![Reply(200, json!({}))], 0, |cli, dir, _| {
                saved(dir, "https://elsewhere.example", "read_token = 'tk_rd_old'");
                cli.env("TAPEKEEP_TOKEN", "tk_adm_ci")
                    .env("TAPEKEEP_READ_TOKEN", "tk_mcp_ci");
            });
            assert_eq!(requests[0].token, "tk_mcp_ci");
        }
        for verb in ["approve", "dismiss"] {
            let args = ["signals", verb, "sigp_01", "--json"];
            let (out, reqs) = configured(
                &args,
                vec![Reply(
                    403,
                    json!({"error":{
                "code":"E_FORBIDDEN","message":"Permission denied","hint":"Sign in"}}),
                )],
                3,
                |cli, dir, url| {
                    saved(
                        dir,
                        url,
                        "token = 'tk_ing_saved'\nread_token = 'tk_rd_saved'",
                    );
                    cli.env("TAPEKEEP_READ_TOKEN", "tk_rd_ci");
                },
            );
            assert_eq!(reqs[0].token, "tk_ing_saved");
            assert!(out.stdout.is_empty());
            let err = serde_json::from_slice::<Value>(&out.stderr).unwrap();
            assert_eq!(err["error"]["code"], "E_FORBIDDEN");
            assert!(
                err["error"]["hint"]
                    .as_str()
                    .unwrap()
                    .contains("Needs an owner or admin token")
            );
            let (out, _) = configured(&args, vec![], 3, |_, dir, url| {
                saved(dir, url, "read_token = 'tk_rd_only'")
            });
            assert!(String::from_utf8_lossy(&out.stderr).contains("owner or admin"));
        }
        let conflict = json!({"error":{"code":"E_CONFLICT","message":"Pending proposal exists","hint":"Review it first"}});
        let (out, _) = run(
            &[
                "signals",
                "propose",
                "--name",
                "dup",
                "--kind",
                "retry_loop",
                "--rationale",
                "New",
                "--json",
            ],
            vec![Reply(409, conflict.clone())],
            5,
        );
        assert!(out.stdout.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stderr).unwrap(),
            conflict
        );
    }

    #[test]
    fn invalid_signal_options_fail_without_a_request() {
        for flags in [
            "",
            "--kind bogus",
            "--kind event_match",
            "--kind event_match --min-matches 2",
            "--kind event_match --event-kind bogus",
            "--kind event_match --tool-status unknown",
            "--kind event_match --tool x --min-matches 1001",
            "--kind trace_metric --metric cost_usd",
            "--kind trace_metric --metric cost_usd --op gt --value NaN",
            "--kind trace_metric --metric input_tokens --op matches --value 1",
            "--kind trace_metric --metric harness --op gt --value 2",
            "--kind retry_loop --min-consecutive 1",
            "--kind retry_loop --pattern x",
            "--kind cache_thrash --max-cache-ratio 1.01",
            "--kind secret_in_prompt --min-redactions 0",
            "--kind scope_drift",
            "--kind latency_spike",
            "--rule-json []",
            "--rule-json bad",
            "--rule-json {} --kind retry_loop",
            "--rule-json {} --tool bash",
        ] {
            for verb in ["preview", "propose"] {
                let mut args = vec!["signals", verb, "--json"];
                if verb == "propose" {
                    args.extend(["--name", "example", "--rationale", "Reason"]);
                }
                args.extend(flags.split_whitespace());
                let (out, _) = run(&args, vec![], 2);
                assert!(out.stdout.is_empty());
                let err = serde_json::from_slice::<Value>(&out.stderr).unwrap();
                assert!(err["error"]["message"].is_string(), "{args:?}");
            }
        }
        for (flag, max) in [("--tool", 256), ("--pattern", 1000)] {
            let long = "x".repeat(max + 1);
            let (out, _) = run(
                &[
                    "signals",
                    "preview",
                    "--kind",
                    "event_match",
                    flag,
                    &long,
                    "--json",
                ],
                vec![],
                2,
            );
            assert!(String::from_utf8_lossy(&out.stderr).contains(flag));
        }
        for options in [
            "preview --kind retry_loop --limit 201",
            "proposals --limit 0",
            "proposals --status open",
            "propose --name a --kind retry_loop",
            "propose --kind retry_loop --rationale b",
            "propose --name a --rationale b --kind retry_loop --sample a b c d e f g h i j k",
            "approve id --rule-json null",
            "approve id --severity low",
            "dismiss ..",
        ] {
            let mut args = vec!["signals", "--json"];
            args.extend(options.split_whitespace());
            let (out, _) = run(&args, vec![], 2);
            assert!(out.stdout.is_empty());
        }
    }

    #[test]
    fn signal_help_fits_one_screen_and_lists_all_kinds() {
        let verbs = ["preview", "propose", "proposals", "approve", "dismiss"];
        for verb in [""].into_iter().chain(verbs) {
            let mut args = vec!["signals"];
            if !verb.is_empty() {
                args.push(verb);
            }
            args.push("--help");
            let (out, _) = run(&args, vec![], 0);
            let help = stdout(out);
            assert!(
                help.lines().count() <= 18 && help.lines().all(|l| l.len() <= 78),
                "{help}"
            );
            assert!(help.contains("--json"));
            if verb.is_empty() {
                for name in verbs {
                    assert!(help.contains(name), "{help}");
                }
            } else if matches!(verb, "preview" | "propose") {
                for name in [
                    "event_match",
                    "trace_metric",
                    "retry_loop",
                    "cache_thrash",
                    "secret_in_prompt",
                    "scope_drift",
                    "latency_spike",
                    "--kind",
                    "--rule-json",
                ] {
                    assert!(help.contains(name), "{help}");
                }
            }
        }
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
