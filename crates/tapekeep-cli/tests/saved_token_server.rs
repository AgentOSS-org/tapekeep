#[cfg(all(test, unix))]
mod saved_token_server {
    use std::fs;
    use std::io::{self, Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::process::{Command, Output, Stdio};
    use std::sync::{Arc, Mutex};
    use std::thread;

    const UPLOAD: &str = "tk_ing_saved";
    const READ: &str = "tk_rd_saved";
    const EVENT: &str = "{\"session_id\":\"a\",\"content\":\"x\"}\n";
    const INIT: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n";

    struct Server {
        url: String,
        seen: Arc<Mutex<String>>,
    }

    impl Server {
        fn answering(head: String) -> io::Result<Self> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let url = format!("http://{}", listener.local_addr()?);
            let seen = Arc::new(Mutex::new(String::new()));
            let log = Arc::clone(&seen);
            thread::spawn(move || {
                for mut conn in listener.incoming().flatten() {
                    let mut buf = [0; 16384];
                    let n = conn.read(&mut buf).unwrap_or(0);
                    if let Ok(mut log) = log.lock() {
                        log.push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                    let _ = write!(
                        conn,
                        "HTTP/1.1 {head}\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
                    );
                }
            });
            Ok(Self { url, seen })
        }

        fn requests(&self) -> String {
            self.seen.lock().map(|s| s.clone()).unwrap_or_default()
        }
    }

    #[test]
    fn an_export_with_damaged_entries_is_saved_and_ends_with_an_error() -> io::Result<()> {
        for (count, code) in [("0", 0), ("1", 1), ("12", 1)] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let url = format!("http://{}", listener.local_addr()?);
            let answering = thread::spawn(move || -> io::Result<String> {
                let (mut conn, _) = listener.accept()?;
                let mut buf = [0; 16384];
                let n = conn.read(&mut buf)?;
                write!(
                    conn,
                    "HTTP/1.1 200 OK\r\ntrailer: x-tapekeep-damaged-entries\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n3\r\n{{}}\n\r\n0\r\nx-tapekeep-damaged-entries: {count}\r\n\r\n"
                )?;
                Ok(String::from_utf8_lossy(&buf[..n]).to_lowercase())
            });
            let home = tempfile::tempdir()?;
            save(home.path(), &url)?;
            let export = ["export", "--format", "jsonl", "--out", "f"];
            let (out, said) = run(home.path(), &export, "")?;
            assert_eq!(out.status.code(), Some(code), "{said}");
            assert_eq!(fs::read(home.path().join("f"))?, b"{}\n");
            assert_eq!(said.contains("can't be read"), code == 1, "{said}");
            assert!(
                code == 0 || said.contains(&format!("{count} entr")),
                "{said}"
            );
            let asked = answering.join().map_err(|_| io::ErrorKind::Other)??;
            assert!(asked.contains("te: trailers"), "{asked}");
        }
        Ok(())
    }

    fn config(home: &Path) -> std::path::PathBuf {
        home.join("config.toml")
    }

    fn save(home: &Path, server: &str) -> io::Result<()> {
        let body = format!(
            "client_id = \"c\"\nhost_label = \"h\"\nnamespace = \"default\"\nserver_url = \"{server}\"\ntoken = \"{UPLOAD}\"\nread_token = \"{READ}\"\ncapture_all_repos = true\nallowed_repos = []\n"
        );
        fs::write(config(home), body)
    }

    fn run(home: &Path, args: &[&str], stdin: &str) -> io::Result<(Output, String)> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
            .args(args)
            .arg("--config-dir")
            .arg(home)
            .arg("--state-dir")
            .arg(home.join("state"))
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut pipe) = child.stdin.take() {
            let _ = pipe.write_all(stdin.as_bytes());
        }
        let out = child.wait_with_output()?;
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok((out, said))
    }

    const COMMANDS: [(&[&str], &str); 11] = [
        (&["search", "word"], ""),
        (&["show", "ses_1"], ""),
        (&["failures"], ""),
        (&["stats"], ""),
        (&["export", "--format", "jsonl", "--out", "f"], ""),
        (&["mcp"], INIT),
        (&["ingest", "--flush"], EVENT),
        (&["watch", "--once"], ""),
        (&["connect", "--no-service", "--all-repos"], ""),
        (&["init", "--all-repos"], ""),
        (&["login", "--read-token", "tk_rd_new"], ""),
    ];

    #[test]
    fn a_saved_token_never_reaches_another_server() {
        for (args, stdin) in COMMANDS {
            let home = tempfile::tempdir().unwrap();
            let other = Server::answering("200 OK".into()).unwrap();
            save(home.path(), "https://team.example").unwrap();
            let before = fs::read_to_string(config(home.path())).unwrap();
            let args = [args, &["--url", &other.url]].concat();
            let (out, said) = run(home.path(), &args, stdin).unwrap();

            assert!(!other.requests().contains("saved"), "{args:?}");
            let after = fs::read_to_string(config(home.path())).unwrap();
            if args[0] == "login" {
                assert!(out.status.success(), "{said}");
                assert!(!after.contains("saved"), "{after}");
                assert!(said.contains("Removed the tokens saved for https://team.example"));
                continue;
            }
            assert!(!out.status.success(), "{args:?}: {said}");
            assert_eq!(other.requests(), "", "{args:?}");
            assert_eq!(after, before, "{args:?}");
            for part in ["https://team.example", &other.url, "--token"] {
                assert!(said.contains(part), "{args:?}: {said}");
            }
        }
    }

    #[test]
    fn a_token_given_for_the_other_server_is_the_only_one_sent() {
        for (args, stdin) in COMMANDS {
            if ["login", "init"].contains(&args[0]) {
                continue;
            }
            let home = tempfile::tempdir().unwrap();
            let other = Server::answering("200 OK".into()).unwrap();
            save(home.path(), "https://team.example").unwrap();
            let args = [args, &["--url", &other.url, "--token", "tk_adm_given"]].concat();
            run(home.path(), &args, stdin).unwrap();
            let seen = other.requests();
            assert!(!seen.contains("saved"), "{args:?}: {seen}");
            if args[0] != "watch" {
                assert!(seen.contains("tk_adm_given"), "{args:?}: {seen}");
            }
        }
    }

    #[test]
    fn a_refused_token_names_the_command_that_saves_a_new_one() {
        for args in [&["search", "word"][..], &["stats"], &["show", "ses_1"]] {
            let home = tempfile::tempdir().unwrap();
            let own = Server::answering("401 Unauthorized".into()).unwrap();
            save(home.path(), &own.url).unwrap();
            let (out, said) = run(home.path(), args, "").unwrap();
            assert_eq!(out.status.code(), Some(3), "{args:?}: {said}");
            for part in ["admin", "tapekeep login --read-token"] {
                assert!(said.contains(part), "{args:?}: {said}");
            }
        }
    }

    #[test]
    fn login_keeps_the_working_token_when_the_server_refuses_the_new_one() {
        let home = tempfile::tempdir().unwrap();
        let own = Server::answering("401 Unauthorized".into()).unwrap();
        save(home.path(), &own.url).unwrap();
        let saved = || fs::read_to_string(config(home.path())).unwrap();
        let before = saved();
        for option in ["--token", "--read-token"] {
            let (out, said) = run(home.path(), &["login", option, "garbage"], "").unwrap();
            assert_eq!(out.status.code(), Some(3), "{said}");
            assert!(said.contains("Nothing was changed"), "{said}");
            assert!(said.contains("--force"), "{said}");
            assert_eq!(saved(), before, "{option}");
        }
        assert!(own.requests().contains("garbage"));
        assert!(
            !own.requests().contains("saved"),
            "only the new token is asked about"
        );

        let (out, said) = run(home.path(), &["login", "--token", "later", "--force"], "").unwrap();
        assert!(out.status.success(), "{said}");
        assert!(saved().contains("token = \"later\""), "{}", saved());
        assert!(!own.requests().contains("later"), "{}", own.requests());
    }

    #[test]
    fn login_saves_a_token_while_the_server_is_away_and_says_so() {
        let home = tempfile::tempdir().unwrap();
        let nobody = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", nobody.local_addr().unwrap());
        drop(nobody);
        save(home.path(), &url).unwrap();
        let (out, said) = run(home.path(), &["login", "--token", "later"], "").unwrap();
        assert!(out.status.success(), "{said}");
        assert!(said.contains("the token was not checked"), "{said}");
        let saved = fs::read_to_string(config(home.path())).unwrap();
        assert!(saved.contains("token = \"later\""), "{saved}");
    }

    #[test]
    fn login_and_ingest_print_one_json_value_when_asked_for_json() {
        let home = tempfile::tempdir().unwrap();
        let (own, team) = (
            Server::answering("200 OK".into()).unwrap(),
            Server::answering("200 OK".into()).unwrap(),
        );
        save(home.path(), &own.url).unwrap();
        let printed = |args: &[&str], stdin: &str| {
            let (out, said) = run(home.path(), args, stdin).unwrap();
            let json = serde_json::from_slice::<serde_json::Value>(&out.stdout);
            (
                out.status.code(),
                json.unwrap_or_else(|e| panic!("{e}: {said}")),
            )
        };
        let login = ["login", "--json", "--token", "tk_ing_x", "--url", &team.url];
        let (code, login) = printed(&login, "");
        assert_eq!(code, Some(0));
        assert_eq!(login["saved_ingest_token"], true);
        assert_eq!(login["saved_read_token"], false);
        assert_eq!(login["token_checked"], true);
        assert_eq!(login["removed_tokens_for"], own.url);
        assert!(
            !login.to_string().contains("tk_ing_x"),
            "no secret: {login}"
        );

        let ingest = ["ingest", "--json", "--all-repos", "--flush"];
        let (code, done) = printed(&ingest, EVENT);
        assert_eq!(code, Some(0));
        assert_eq!(
            (&done["queued_events"], &done["sent_uploads"]),
            (&1.into(), &1.into())
        );
        let (code, partly) = printed(&ingest[..3], &format!("{{\n{EVENT}"));
        assert_eq!(code, Some(2));
        assert_eq!(partly["skipped"], 1);
        assert_eq!(partly["skipped_lines"][0]["line"], 1);
        assert!(partly["sent_uploads"].is_null());
    }

    #[test]
    fn a_saved_token_goes_to_its_own_server_but_follows_no_redirect() {
        for (args, stdin) in COMMANDS {
            if ["login", "init", "watch", "connect"].contains(&args[0]) {
                continue;
            }
            let home = tempfile::tempdir().unwrap();
            let elsewhere = Server::answering("200 OK".into()).unwrap();
            let own = Server::answering(format!(
                "307 Temporary Redirect\r\nlocation: {}/x",
                elsewhere.url
            ))
            .unwrap();
            save(home.path(), &own.url).unwrap();
            let args = [args, &["--url", &own.url]].concat();
            run(home.path(), &args, stdin).unwrap();
            assert!(own.requests().contains("saved"), "{args:?}");
            assert_eq!(elsewhere.requests(), "", "{args:?}");
        }
    }

    #[test]
    fn login_to_a_team_does_not_take_all_repos_along_from_the_own_archive() {
        const TEAM_CONFIG: &str = "namespace = \"default\"";
        for (own, all_repos) in [
            (
                "namespace = \"local\"\nlocal_archive = \"/data/archive.db\"",
                false,
            ),
            ("namespace = \"local\"", false),
            (TEAM_CONFIG, true),
        ] {
            let home = tempfile::tempdir().unwrap();
            // The default port may already serve a real archive on this machine.
            let local = Server::answering("200 OK".into()).unwrap();
            save(home.path(), &local.url).unwrap();
            let saved = || fs::read_to_string(config(home.path())).unwrap();
            fs::write(config(home.path()), saved().replace(TEAM_CONFIG, own)).unwrap();
            let login = |url| {
                let args = ["login", "--url", url, "--token", "tk_ing_team"];
                let (out, said) = run(home.path(), &args, "").unwrap();
                assert!(out.status.success(), "{said}");
                (saved().contains("capture_all_repos = true"), said)
            };
            assert!(login(&local.url).0, "{own}");
            let (sends_all, said) = login("https://team.example");
            assert_eq!(sends_all, all_repos, "{own}");
            assert_eq!(said.contains("No repo is sent"), !all_repos, "{said}");
        }
    }
}
