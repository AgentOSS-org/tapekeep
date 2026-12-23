#[cfg(test)]
#[cfg(unix)]
mod ports;

#[cfg(test)]
#[cfg(unix)]
mod join_a_team {
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, UdpSocket};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::{Command, Output};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use tempfile::TempDir;

    const DAEMON: &str = include_str!("fake_tapekeepd.py");

    struct Server {
        port: u16,
        seen: Arc<Mutex<String>>,
    }

    impl Server {
        fn with_sessions(sessions: &str) -> Self {
            let body = format!(
                r#"{{"actor_handle":"alice","token_scope":"ingest","main":{{"total":{sessions}}}}}"#
            );
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = Arc::new(Mutex::new(String::new()));
            let log = Arc::clone(&seen);
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut buf = [0; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    log.lock()
                        .unwrap()
                        .push_str(&String::from_utf8_lossy(&buf[..n]));
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Self { port, seen }
        }

        fn url(&self) -> String {
            format!("http://127.0.0.1:{}", self.port)
        }

        fn requests(&self) -> String {
            self.seen.lock().unwrap().clone()
        }
    }

    struct Home {
        dir: TempDir,
        port: u16,
        _held: UdpSocket,
    }

    impl Home {
        fn new() -> Self {
            let dir = tempfile::Builder::new()
                .prefix("John Smith ")
                .tempdir()
                .unwrap();
            let (port, held) = super::ports::reserve();
            let home = Self {
                dir,
                port,
                _held: held,
            };
            fs::write(home.path("tapekeepd"), DAEMON).unwrap();
            fs::set_permissions(home.path("tapekeepd"), fs::Permissions::from_mode(0o755)).unwrap();
            home
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }

        fn run(&self, args: &[&str]) -> Output {
            Command::new(env!("CARGO_BIN_EXE_tapekeep"))
                .args(args)
                .env_clear()
                .env("HOME", self.dir.path())
                .env("USER", "tester")
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap()
        }

        fn ok(&self, args: &[&str]) -> String {
            let out = self.run(args);
            assert!(out.status.success(), "{args:?}: {}", text(&out));
            text(&out)
        }

        fn up(&self, more: &[&str]) -> Output {
            let (port, daemon) = (self.port.to_string(), self.path("tapekeepd"));
            let args = ["up", "--once", "--port", &port, "--tapekeepd"];
            self.run(&[&args[..], &[daemon.to_str().unwrap()], more].concat())
        }

        fn up_with_sessions(&self, sessions: &str) -> Server {
            let archive = Server::with_sessions(sessions);
            let backend = self.path(&format!("backend-{}", self.port));
            fs::write(backend, archive.port.to_string()).unwrap();
            let out = self.up(&[]);
            assert!(out.status.success(), "{}", text(&out));
            archive
        }

        fn connect(&self, team: &Server) -> String {
            self.connect_with(team, &["--all-repos"])
        }

        fn connect_with(&self, team: &Server, more: &[&str]) -> String {
            let args = ["connect", "--no-service", "--token", "tk_ing_team", "--url"];
            self.ok(&[&args[..], &[&team.url()], more].concat())
        }

        fn write_chat(&self, time: &str) {
            let chat = self.path(".claude/projects/-home-tester-live/a.jsonl");
            fs::create_dir_all(chat.parent().unwrap()).unwrap();
            let line = serde_json::json!({
                "type": "user", "uuid": "u1", "timestamp": time, "cwd": "/home/tester/live",
                "sessionId": "aaaaaaaa-1111-4111-8111-000000000001",
                "message": {"role": "user", "content": "hello"},
            });
            fs::write(chat, format!("{line}\n")).unwrap();
        }

        fn border(&self) -> Option<String> {
            let config = self.config();
            let line = config
                .lines()
                .find_map(|l| l.strip_prefix("send_from = "))?;
            Some(line.trim_matches('"').to_string())
        }

        fn config(&self) -> String {
            fs::read_to_string(self.path(".config/tapekeep/config.toml")).unwrap()
        }

        fn stop_server(&self) {
            let _ = fs::remove_file(self.path(&format!("serving-{}", self.port)));
            let end = Instant::now() + Duration::from_secs(10);
            while TcpListener::bind(("127.0.0.1", self.port)).is_err() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            self.stop_server();
        }
    }

    fn text(out: &Output) -> String {
        let all = [&out.stdout[..], &out.stderr].concat();
        String::from_utf8_lossy(&all).into_owned()
    }

    #[test]
    fn connect_says_that_the_older_sessions_stay_here() {
        let home = Home::new();
        let archive = home.up_with_sessions("412");
        let team = Server::with_sessions("0");
        let said = home.connect(&team);
        let expected = format!(
            "Your 412 older sessions stay on this computer. Your team can't see them.\n\
             From now on, new messages go to {}. A chat that is open now is split: its beginning stays here.\n\
             To look at the old ones, open http://127.0.0.1:{}/sessions\n\
             Don't run `tapekeep up` for that: it stops sending to your team.\n",
            team.url(),
            home.port
        );
        assert!(said.contains(&expected), "{said}");
        assert!(said.contains("Archive  : new messages go to your team\n"));
        assert!(!said.contains("is in the archive"), "{said}");
        assert!(archive.requests().contains("Bearer tk_exp_local"));
        assert!(!team.requests().contains("tk_exp_local"));

        assert!(!home.connect(&team).contains("older session"));
        let url = format!("http://127.0.0.1:{}/sessions", home.port);
        let line = format!("Older Sessions   : on this computer. To look at them, open {url}\n");
        assert!(home.ok(&["status"]).contains(&line));
        home.stop_server();
        let start = format!("To look at them, run this and open {url}\n");
        assert!(home.ok(&["status"]).contains(&start));
    }

    #[test]
    fn connect_says_what_goes_when_only_some_repos_are_named() {
        for (more, sentence, archive) in [
            (
                &["--opt-in-only"][..],
                "Nothing goes to TEAM until you name a repo with `--allow-repo`.\n",
                "Archive  : nothing goes there until you name a repo with `--allow-repo`\n",
            ),
            (
                &["--allow-repo", "acme/web", "--allow-repo", "acme/api"],
                "From now on, new messages from acme/web, acme/api go to TEAM, and nothing from other repos. ",
                "Archive  : new messages from the repos above go to your team\n",
            ),
        ] {
            let home = Home::new();
            let _archive = home.up_with_sessions("3");
            let team = Server::with_sessions("0");
            let said = home.connect_with(&team, more);
            for part in [&sentence.replace("TEAM", &team.url()), archive] {
                assert!(said.contains(part), "{part}: {said}");
            }
            assert!(!said.contains("is in the archive"), "{said}");
        }
    }

    #[test]
    fn what_was_written_before_joining_is_left_out_and_counted() {
        let home = Home::new();
        let _archive = home.up_with_sessions("1");
        home.write_chat("2026-12-22T10:00:00Z");
        let team = Server::with_sessions("0");
        let said = home.connect(&team);
        let not_sent = "1 chat, or its beginning, is from before you joined. Your team doesn't get that, it stays on this computer.";
        let how = "If some of it isn't in your own archive yet, run `tapekeep up --leave-team`, then connect again.";
        assert!(
            said.contains(&format!("Not Sent : {not_sent} {how}\n")),
            "{said}"
        );
        assert!(
            !team.requests().contains("/v1/ingest"),
            "{}",
            team.requests()
        );
        assert!(
            home.ok(&["status"])
                .contains(&format!("Not Sent         : {not_sent}\n"))
        );
        let json: serde_json::Value =
            serde_json::from_str(&home.ok(&["--json", "status"])).unwrap();
        assert_eq!(json["chats_not_sent"], 1);
        assert_eq!(json["send_from"].as_str(), home.border().as_deref());
    }

    #[test]
    fn the_border_moves_only_with_the_server() {
        let home = Home::new();
        let (first, second) = (Server::with_sessions("0"), Server::with_sessions("0"));
        home.ok(&["login", "--read-token", "tk_rd_team", "--url", &first.url()]);
        let said = home.connect(&first);
        assert_eq!(home.border(), None, "a new computer has no border: {said}");
        assert!(!said.contains("before now"), "{said}");

        let said = home.connect(&second);
        let what =
            "What was written before now isn't sent there.\nFrom now on, new messages go to ";
        assert!(said.contains(&format!("{what}{}.", second.url())), "{said}");
        let border = home.border();
        assert!(border.is_some());

        let url = second.url();
        home.ok(&[
            "connect",
            "--no-service",
            "--token",
            "tk_ing_new",
            "--url",
            &url,
        ]);
        home.ok(&["login", "--token", "tk_ing_third", "--url", &url]);
        assert_eq!(home.border(), border, "a new token isn't a new server");

        let mut before = border;
        for command in [&["login"][..], &["init"], &["connect", "--no-service"]] {
            for server in [&first, &second] {
                home.ok(&[command, &["--token", "tk_ing_team", "--url", &server.url()]].concat());
                let border = home.border();
                assert!(border > before, "{command:?}: {border:?}, was {before:?}");
                before = border;
            }
        }
        assert!(home.up(&["--leave-team"]).status.success());
        assert_eq!(home.border(), None, "the own archive gets everything");
    }

    #[test]
    fn an_archive_in_its_own_place_keeps_its_port_and_its_place() {
        let home = Home::new();
        let db = home.path("my archive.db");
        let db = db.to_str().unwrap();
        assert!(home.up(&["--db", db]).status.success());
        let team = Server::with_sessions("0");
        home.connect(&team);
        home.stop_server();
        let said = home.ok(&["status"]);
        let there = format!(" serve --listen 127.0.0.1:{}\n", home.port);
        assert!(said.contains(&there), "{said}");
        let hint = format!("`tapekeep up --leave-team --db '{db}'`");
        let said = text(&home.up(&[]));
        assert!(said.contains(&hint), "{said}");

        let config = home.path(".config/tapekeep/config.toml");
        let at_the_old_port = format!("http://127.0.0.1:{}", home.port);
        let tunnel = home.config().replace(&team.url(), &at_the_old_port);
        fs::write(config, tunnel).unwrap();
        let said = home.ok(&["status"]);
        let beside = format!("open http://127.0.0.1:{}/sessions\n", home.port + 1);
        assert!(said.contains(&beside), "{said}");
    }

    #[test]
    fn json_names_the_older_sessions_and_nothing_after_leaving_the_team() {
        let home = Home::new();
        let _archive = home.up_with_sessions("412");
        assert!(!home.ok(&["status"]).contains("Older Sessions"));
        let team = Server::with_sessions("0");
        let args = [
            "--json",
            "connect",
            "--no-service",
            "--all-repos",
            "--token",
            "tk_ing_team",
        ];
        let said = home.ok(&[&args[..], &["--url", &team.url()]].concat());
        let said: serde_json::Value = serde_json::from_str(&said).unwrap();
        let url = format!("http://127.0.0.1:{}/sessions", home.port);
        let db = home.path(".local/state/tapekeep/local-archive.db");
        assert_eq!(
            said["older_sessions"],
            serde_json::json!({"archive": db, "count": 412, "url": url, "start_command": null})
        );
        assert!(home.up(&["--leave-team"]).status.success());
        assert!(!home.ok(&["status"]).contains("Older Sessions"));
    }

    #[test]
    fn connect_goes_on_when_the_number_is_one_or_none_or_unknown() {
        for (sessions, wanted) in [
            ("1", Some("1 older session stays on this computer. ")),
            ("0", None),
            ("\"?\"", Some("Your older sessions stay on this computer. ")),
        ] {
            let home = Home::new();
            let _archive = home.up_with_sessions(sessions);
            let said = home.connect(&Server::with_sessions("0"));
            match wanted {
                Some(wanted) => assert!(said.contains(wanted), "{said}"),
                None => assert!(!said.contains("older session"), "{said}"),
            }
        }
        let new_here = Home::new().connect(&Server::with_sessions("5"));
        assert!(!new_here.contains("older session"), "{new_here}");
        assert!(new_here.contains("everything read so far is in the archive"));
    }

    #[test]
    fn connect_shows_how_to_start_the_old_server_when_it_is_off() {
        let home = Home::new();
        let _archive = home.up_with_sessions("412");
        home.stop_server();
        let said = home.connect(&Server::with_sessions("0"));
        let db = home.path(".local/state/tapekeep/local-archive.db");
        let port = home.port;
        for part in [
            "Your older sessions stay on this computer. ".to_string(),
            format!("open http://127.0.0.1:{port}/sessions\n"),
            format!(" --db '{}' serve --listen 127.0.0.1:{port}\n", db.display()),
        ] {
            assert!(said.contains(&part), "{part}: {said}");
        }
    }

    #[test]
    fn what_waits_for_the_old_archive_names_a_command_that_sends_it() {
        let home = Home::new();
        let _archive = home.up_with_sessions("1");
        home.stop_server();
        home.write_chat("2026-12-22T10:00:00Z");
        let _ = home.run(&["watch", "--once"]);
        let said = home.connect(&Server::with_sessions("0"));
        let db = home.path(".local/state/tapekeep/local-archive.db");
        let up = format!("run `tapekeep up --leave-team --db '{}'`", db.display());
        assert!(said.contains(&up), "{said}");
    }

    #[test]
    fn up_leaves_a_team_only_when_told_to() {
        let home = Home::new();
        let _archive = home.up_with_sessions("2");
        let team = Server::with_sessions("0");
        home.connect(&team);
        let before = home.config();
        let what = format!("This stops sending to {}. New messages stay", team.url());

        let out = home.up(&[]);
        assert_eq!(out.status.code(), Some(2), "{}", text(&out));
        for part in [&what, "`tapekeep connect`", "tapekeep up --leave-team"] {
            assert!(text(&out).contains(part), "{part}: {}", text(&out));
        }
        assert_eq!(home.config(), before);

        let out = home.up(&["--leave-team"]);
        assert!(out.status.success(), "{}", text(&out));
        assert!(text(&out).contains(&what), "{}", text(&out));
        assert!(!home.config().contains("tk_ing_team"));
        let again = home.up(&[]);
        assert!(again.status.success(), "{}", text(&again));
    }
}
