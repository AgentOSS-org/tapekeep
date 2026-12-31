#[cfg(test)]
mod ux_polish {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::process::Command;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread;

    use serde_json::{Value, json};
    use tempfile::TempDir;

    struct StubServer {
        addr: String,
        requests: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl StubServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
        {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind stub server");
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let reqs_bg = Arc::clone(&requests);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let handler = Arc::new(handler);

            let handle = thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).ok();
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut first_line = String::new();
                            if reader.read_line(&mut first_line).is_err() || first_line.is_empty() {
                                continue;
                            }
                            let mut line = String::new();
                            while reader.read_line(&mut line).is_ok() {
                                if line == "\r\n" || line == "\n" || line.is_empty() {
                                    break;
                                }
                                line.clear();
                            }
                            let target = first_line
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("/")
                                .to_string();
                            reqs_bg.lock().unwrap().push(target.clone());
                            let (status, content_type, body) = handler(&target);
                            let reason = match status {
                                200 => "OK",
                                400 => "Bad Request",
                                _ => "Error",
                            };
                            let header = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(&body);
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                addr: format!("http://{addr}"),
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for StubServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn cli_cmd(dir: &TempDir) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tapekeep"));
        cmd.env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("cfg"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("NO_COLOR", "1")
            .env("CI", "1");
        cmd
    }

    #[test]
    fn root_help_shows_grouped_categories_and_export_mentions_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let root = cli_cmd(&dir).arg("--help").output().unwrap();
        assert!(root.status.success());
        let stdout = String::from_utf8_lossy(&root.stdout);
        for section in [
            "Start here:",
            "Every day:",
            "Connect & fix:",
            "tapekeep help --all",
        ] {
            assert!(stdout.contains(section), "missing {section}:\n{stdout}");
        }
        assert!(
            stdout.lines().count() <= 36,
            "main help should fit on one screen (got {} lines):\n{stdout}",
            stdout.lines().count()
        );

        let all_help = cli_cmd(&dir).args(["help", "--all"]).output().unwrap();
        assert!(all_help.status.success());
        let all_out = String::from_utf8_lossy(&all_help.stdout);
        assert!(all_out.contains("More commands:"), "{all_out}");
        for cmd in ["dataset", "discover", "completions", "uninstall", "watch"] {
            assert!(all_out.contains(cmd), "missing {cmd}:\n{all_out}");
        }

        let export_help = cli_cmd(&dir).args(["export", "--help"]).output().unwrap();
        assert!(export_help.status.success());
        let out = String::from_utf8_lossy(&export_help.stdout);
        assert!(out.contains("'-'"), "{out}");
        assert!(!out.contains("Start here:"), "{out}");
    }

    #[test]
    fn search_detects_more_results_without_breaking_json_mode() {
        let server = StubServer::start(|target| {
            let limit: usize = target
                .split("limit=")
                .nth(1)
                .and_then(|rest| rest.split('&').next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(20);
            let all = [
                json!({ "session_uid": "ses_1", "harness": "codex", "repo_slug": "github.com/acme/api", "title": "First" }),
                json!({ "session_uid": "ses_2", "harness": "codex", "repo_slug": "github.com/acme/api", "title": "Second" }),
                json!({ "session_uid": "ses_3", "harness": "codex", "repo_slug": "github.com/acme/api", "title": "Third" }),
            ];
            let body = serde_json::to_vec(&all[..limit.min(all.len())]).unwrap();
            (200, "application/json", body)
        });

        let dir = tempfile::tempdir().unwrap();
        let capped = cli_cmd(&dir)
            .args([
                "--url",
                &server.addr,
                "--token",
                "tk_rd_test",
                "search",
                "--limit",
                "2",
            ])
            .output()
            .unwrap();
        assert!(capped.status.success(), "{capped:?}");
        let out = String::from_utf8_lossy(&capped.stdout);
        assert!(out.contains("ses_1") && out.contains("ses_2"), "{out}");
        assert!(
            !out.contains("ses_3"),
            "probe row must not be printed:\n{out}"
        );
        assert!(
            out.contains("2 session(s) shown (more match; pass --limit <N> to see more)."),
            "{out}"
        );

        let exact = cli_cmd(&dir)
            .args([
                "--url",
                &server.addr,
                "--token",
                "tk_rd_test",
                "search",
                "--limit",
                "5",
            ])
            .output()
            .unwrap();
        assert!(exact.status.success(), "{exact:?}");
        let out = String::from_utf8_lossy(&exact.stdout);
        assert!(
            out.contains("3 session(s). Inspect one: tapekeep show ses_1"),
            "{out}"
        );
        assert!(!out.contains("more match"), "{out}");

        let as_json = cli_cmd(&dir)
            .args([
                "--url",
                &server.addr,
                "--token",
                "tk_rd_test",
                "--json",
                "search",
                "--limit",
                "2",
            ])
            .output()
            .unwrap();
        assert!(as_json.status.success(), "{as_json:?}");
        let parsed: Value = serde_json::from_slice(&as_json.stdout).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 2);

        let seen = server.requests();
        assert!(
            seen[0].contains("limit=3"),
            "human mode probes limit+1: {seen:?}"
        );
        assert!(
            seen[2].contains("limit=2"),
            "json mode requests exact limit: {seen:?}"
        );
    }

    #[test]
    fn export_stdout_streams_pure_jsonl_and_rejects_json_combination() {
        let payload = "{\"session_uid\":\"ses_1\"}\n{\"session_uid\":\"ses_2\"}\n";
        let server = StubServer::start(move |target| {
            if target.starts_with("/v1/export") {
                (200, "application/x-ndjson", payload.as_bytes().to_vec())
            } else {
                (200, "application/json", b"[]".to_vec())
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let streamed = cli_cmd(&dir)
            .current_dir(dir.path())
            .args([
                "--url",
                &server.addr,
                "--token",
                "tk_exp_test",
                "export",
                "--format",
                "jsonl",
                "--out",
                "-",
            ])
            .output()
            .unwrap();
        assert!(streamed.status.success(), "{streamed:?}");
        assert_eq!(String::from_utf8_lossy(&streamed.stdout), payload);
        assert!(
            streamed.stderr.is_empty(),
            "clean stdout export should not clutter stderr: {:?}",
            String::from_utf8_lossy(&streamed.stderr)
        );
        assert!(
            !dir.path().join("-").exists(),
            "must not create a literal '-' file"
        );

        let conflict = cli_cmd(&dir)
            .args([
                "--url",
                &server.addr,
                "--token",
                "tk_exp_test",
                "--json",
                "export",
                "--format",
                "jsonl",
                "--out",
                "-",
            ])
            .output()
            .unwrap();
        assert_eq!(conflict.status.code(), Some(2));
        assert!(conflict.stdout.is_empty());
        let err: Value = serde_json::from_slice(&conflict.stderr).unwrap();
        assert_eq!(err["error"]["code"], "E_INVALID_INPUT");
    }

    #[test]
    fn zero_match_repo_filter_hints_full_slug_for_export_and_search() {
        let server = StubServer::start(|target| {
            if target.starts_with("/v1/export") {
                (200, "application/x-ndjson", Vec::new())
            } else if target.contains("repo=acme") {
                (200, "application/json", b"[]".to_vec())
            } else {
                let body = serde_json::to_vec(&json!([
                    { "session_uid": "ses_1", "repo_slug": "github.com/acme/orders-api" },
                    { "session_uid": "ses_2", "repo_slug": "github.com/other/app" },
                ]))
                .unwrap();
                (200, "application/json", body)
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let export_stdout = cli_cmd(&dir)
            .args([
                "--url",
                &server.addr,
                "--token",
                "tk_rd_test",
                "export",
                "--format",
                "jsonl",
                "--repo",
                "acme/orders-api",
                "--out",
                "-",
            ])
            .output()
            .unwrap();
        assert!(export_stdout.status.success(), "{export_stdout:?}");
        assert!(export_stdout.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&export_stdout.stderr);
        assert!(
            stderr.contains("Did you mean --repo github.com/acme/orders-api?"),
            "{stderr}"
        );

        let search = cli_cmd(&dir)
            .args([
                "--url",
                &server.addr,
                "--token",
                "tk_rd_test",
                "search",
                "--repo",
                "acme/orders-api",
            ])
            .output()
            .unwrap();
        assert!(search.status.success(), "{search:?}");
        let stdout = String::from_utf8_lossy(&search.stdout);
        assert!(
            stdout.contains("Did you mean --repo github.com/acme/orders-api?"),
            "{stdout}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn demo_explicit_port_passes_exact_listen_address() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("demo-args.txt");
        let fake_daemon = dir.path().join("tapekeepd");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
            args_file.display()
        );
        std::fs::write(&fake_daemon, script).unwrap();
        std::fs::set_permissions(&fake_daemon, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = cli_cmd(&dir)
            .args([
                "demo",
                "--port",
                "18765",
                "--tapekeepd",
                fake_daemon.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let args = std::fs::read_to_string(&args_file).unwrap();
        assert_eq!(args, "demo\n--listen\n127.0.0.1:18765\n");
    }
}
