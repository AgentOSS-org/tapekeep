#[cfg(test)]
#[cfg(target_os = "linux")]
mod connect_asks {
    use std::fs::{self, OpenOptions};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::process::{Command, Output};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use tempfile::TempDir;

    // why: connect asks only at a terminal, and this gives it one and types the answer
    const TERMINAL: &str = r#"
import os, pty, sys
pid, screen = pty.fork()
if pid == 0:
    os.execv(sys.argv[2], sys.argv[2:])
said, answer = b"", sys.argv[1].encode()
while True:
    try:
        part = os.read(screen, 4096)
    except OSError:
        break
    if not part:
        break
    said += part
    if answer and said.endswith(b"[y/N] "):
        os.write(screen, answer)
        answer = b""
sys.stdout.write(said.decode().replace("\r\n", "\n"))
sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
"#;

    struct Team {
        url: String,
        seen: Arc<Mutex<String>>,
    }

    impl Team {
        fn start() -> Self {
            let body = r#"{"actor_handle":"kwalsh","token_scope":"ingest"}"#;
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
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
            Self { url, seen }
        }

        fn got_chats(&self) -> bool {
            self.seen.lock().unwrap().contains("POST ")
        }

        fn was_asked(&self) -> bool {
            !self.seen.lock().unwrap().is_empty()
        }
    }

    struct Home(TempDir);

    impl Home {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.path().join(rel)
        }

        fn repo(&self, name: &str) {
            let git = self.path(name).join(".git");
            fs::create_dir_all(&git).unwrap();
            let config = format!("[remote \"origin\"]\n\turl = git@github.com:acme/{name}.git\n");
            fs::write(git.join("config"), config).unwrap();
        }

        fn chat(&self, folder: &str, number: usize, message: usize) {
            let logs = self.path(".claude/projects").join(folder);
            fs::create_dir_all(&logs).unwrap();
            fs::create_dir_all(self.path(folder)).unwrap();
            let id = format!("aaaaaaaa-1111-4111-8111-{number:012}");
            let line = serde_json::json!({
                "type": "user", "uuid": format!("{number}-{message}"), "sessionId": id,
                "cwd": self.path(folder), "timestamp": "2026-12-22T10:00:00Z",
                "message": {"role": "user", "content": format!("hello {message}")},
            });
            let log = logs.join(format!("{id}.jsonl"));
            let mut log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .unwrap();
            writeln!(log, "{line}").unwrap();
        }

        fn command(&self, program: &str) -> Command {
            let mut command = Command::new(program);
            command
                .env_clear()
                .env("HOME", self.0.path())
                .env("USER", "tester")
                .env("PATH", "/usr/bin:/bin");
            command
        }

        fn connect(&self, team: &Team, more: &[&str]) -> Output {
            self.command(env!("CARGO_BIN_EXE_tapekeep"))
                .args(["connect", "--no-service", "--token", "tk_ing_team"])
                .args(["--url", &team.url])
                .args(more)
                .output()
                .unwrap()
        }

        fn connect_at_a_terminal(&self, team: &Team, answer: &str) -> String {
            self.run_at_a_terminal(&["connect", "--no-service"], team, answer)
        }

        fn run_at_a_terminal(&self, command: &[&str], team: &Team, answer: &str) -> String {
            let out = self
                .command("python3")
                .args(["-c", TERMINAL, answer, env!("CARGO_BIN_EXE_tapekeep")])
                .args(command)
                .args(["--token", "tk_ing_team", "--url", &team.url])
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", text(&out));
            text(&out)
        }

        fn run(&self, args: &[&str]) -> Output {
            self.command(env!("CARGO_BIN_EXE_tapekeep"))
                .args(args)
                .output()
                .unwrap()
        }

        fn sub_agent(&self, folder: &str, number: usize) {
            let id = format!("aaaaaaaa-1111-4111-8111-{number:012}");
            let logs = self.path(".claude/projects").join(folder).join(&id);
            fs::create_dir_all(logs.join("subagents")).unwrap();
            let line = serde_json::json!({
                "type": "user", "uuid": format!("sub-{number}"), "sessionId": id,
                "agentId": "a1b2c3", "isSidechain": true,
                "cwd": self.path(folder), "timestamp": "2026-12-22T10:00:00Z",
                "message": {"role": "user", "content": "look around"},
            });
            fs::write(
                logs.join("subagents/agent-a1b2c3.jsonl"),
                format!("{line}\n"),
            )
            .unwrap();
        }

        fn is_connected(&self) -> bool {
            fs::read_to_string(self.path(".config/tapekeep/config.toml"))
                .is_ok_and(|config| config.contains("tk_ing_team"))
        }
    }

    fn text(out: &Output) -> String {
        let all = [&out.stdout[..], &out.stderr].concat();
        String::from_utf8_lossy(&all).into_owned()
    }

    fn home_with_chats() -> Home {
        let home = Home::new();
        for name in ["shop", "api", "secret"] {
            home.repo(name);
        }
        fs::write(home.path("secret/.traceignore"), "*\n").unwrap();
        for (folder, number) in [
            ("shop", 1),
            ("shop", 2),
            ("api", 3),
            ("secret", 4),
            ("notes", 5),
        ] {
            home.chat(folder, number, 1);
        }
        home
    }

    #[test]
    fn a_new_computer_sends_nothing_before_a_yes() {
        let (home, team) = (home_with_chats(), Team::start());
        for answer in ["\n", "n\n", "tapekeep mcp config --write\n"] {
            let said = home.connect_at_a_terminal(&team, answer);
            let list = "\n\
                \x20 github.com/acme/shop   2 chats\n\
                \x20 github.com/acme/api    1 chat\n\
                \x20 in no repo             1 chat, only for you and people with the right to audit\n\
                \n\
                These 4 chats are sent now, and new chats from every repo from now on.";
            assert!(said.contains(list), "{said}");
            let left_out = "\n1 more chat is left out by a .traceignore. If you take it away later, it goes to the team too.\n";
            assert!(said.contains(left_out), "{said}");
            assert!(!said.contains("secret"), "{said}");
            assert!(said.contains("Nothing was sent, and nothing has changed."));
            assert!(said.contains("--allow-repo github.com/acme/shop\n"));
            assert!(!team.got_chats() && !home.is_connected());
        }
        let said = home.connect_at_a_terminal(&team, "y\n");
        assert!(said.contains(" as @kwalsh "), "{said}");
        assert!(team.got_chats() && home.is_connected());
    }

    #[test]
    fn without_a_terminal_it_stops_before_it_talks_to_the_server() {
        let (home, team) = (home_with_chats(), Team::start());
        for more in [&[][..], &["--json"]] {
            let out = home.connect(&team, more);
            assert_eq!(out.status.code(), Some(2), "{}", text(&out));
            for part in ["Nothing was sent.", "--all-repos", "--allow-repo"] {
                assert!(text(&out).contains(part), "{part}: {}", text(&out));
            }
            assert!(!team.was_asked() && !home.is_connected());
        }
        for more in [
            &["--all-repos"][..],
            &["--allow-repo", "github.com/acme/api"],
            &["--opt-in-only"],
        ] {
            let out = home.connect(&team, more);
            assert!(out.status.success(), "{}", text(&out));
        }
        let both = home.connect(&team, &["--all-repos", "--allow-repo", "x"]);
        assert_eq!(both.status.code(), Some(2));
    }

    #[test]
    fn only_what_would_go_now_is_counted_and_a_new_token_needs_no_answer() {
        let (home, team) = (home_with_chats(), Team::start());
        let api = ["--allow-repo", "github.com/acme/api"];
        assert!(home.connect(&team, &api).status.success());
        assert_eq!(home.connect(&team, &[]).status.code(), Some(2));
        let said = home.connect_at_a_terminal(&team, "\n");
        assert!(said.contains("shop   2 chats\n"), "{said}");
        assert!(!said.contains("  github.com/acme/api "), "{said}");
        assert!(said.contains("These 3 chats are sent now"), "{said}");

        assert!(home.connect(&team, &["--all-repos"]).status.success());
        assert!(home.connect(&team, &[]).status.success(), "a new token");
        let second = Team::start();
        let out = home.connect(&second, &[]);
        assert!(out.status.success(), "nothing old goes: {}", text(&out));
        assert!(!second.got_chats());
    }

    #[test]
    fn with_a_border_the_question_says_nothing_about_left_out_chats() {
        let (home, team) = (home_with_chats(), Team::start());
        let api = ["--allow-repo", "github.com/acme/api"];
        assert!(home.connect(&team, &api).status.success());
        let said = home.connect_at_a_terminal(&team, "\n");
        assert!(said.contains("left out by a .traceignore"), "{said}");

        let path = home.path(".config/tapekeep/config.toml");
        let config = fs::read_to_string(&path).unwrap();
        let border = "send_from = \"2026-12-22T11:00:00Z\"\n";
        fs::write(&path, format!("{border}{config}")).unwrap();
        let said = home.connect_at_a_terminal(&team, "\n");
        assert!(said.contains("[y/N]"), "{said}");
        assert!(!said.contains(".traceignore"), "{said}");
    }

    #[test]
    fn a_repo_named_later_says_how_many_older_chats_go() {
        let (home, team) = (home_with_chats(), Team::start());
        let api = ["--allow-repo", "github.com/acme/api"];
        let both = [&api[..], &["--allow-repo", "github.com/acme/shop"]].concat();
        let line =
            |chats: &str| format!("{chats} to {} now. This can't be taken back.\n", team.url);
        let said = text(&home.connect(&team, &api));
        assert!(
            said.contains(&line("\n1 older chat of github.com/acme/api goes")),
            "{said}"
        );
        let said = text(&home.run(&[&["init"][..], &both].concat()));
        let shop = line("\n2 older chats of github.com/acme/shop go");
        assert!(said.contains(&shop), "{said}");
        let said = text(&home.connect(&team, &both));
        assert!(!said.contains("older chat"), "init has said it: {said}");

        let second = Team::start();
        let said = text(&home.connect(&second, &["--allow-repo", "github.com/acme/web"]));
        assert!(!said.contains("older chat"), "nothing old goes: {said}");
    }

    #[test]
    fn login_asks_the_same_as_connect() {
        let (home, team) = (home_with_chats(), Team::start());
        assert!(home.run(&["init", "--all-repos"]).status.success());
        let login = ["login", "--token", "tk_ing_team", "--url", &team.url];
        let out = home.run(&login);
        assert_eq!(out.status.code(), Some(2), "{}", text(&out));
        assert!(text(&out).contains("Nothing was sent."), "{}", text(&out));
        let said = home.run_at_a_terminal(&["login"], &team, "\n");
        assert!(said.contains("These 4 chats are sent now"), "{said}");
        assert!(!home.is_connected());

        let read = ["login", "--read-token", "tk_rd_team", "--url", &team.url];
        assert!(home.run(&read).status.success(), "nothing is sent with it");
        let named = [&login[..], &["--allow-repo", "github.com/acme/shop"]].concat();
        let said = text(&home.run(&named));
        assert!(
            said.contains("\n2 older chats of github.com/acme/shop go to "),
            "{said}"
        );
        assert!(home.is_connected());
    }

    #[test]
    fn chats_that_were_read_before_a_server_was_known_count_and_obey_the_list() {
        let (home, team) = (home_with_chats(), Team::start());
        assert!(home.run(&["init", "--all-repos"]).status.success());
        assert!(home.run(&["watch", "--once"]).status.success());
        home.chat("api", 3, 2);
        let said = home.connect_at_a_terminal(&team, "\n");
        assert!(said.contains("These 4 chats are sent now"), "{said}");
        let gone = ".claude/projects/shop/aaaaaaaa-1111-4111-8111-000000000001.jsonl";
        fs::remove_file(home.path(gone)).unwrap();

        let said = text(&home.connect(&team, &["--allow-repo", "github.com/acme/api"]));
        assert!(
            said.contains("\n1 older chat of github.com/acme/api goes to "),
            "{said}"
        );
        assert!(said.contains("1 entry kept for "), "{said}");
        assert!(
            said.contains("local-archive.db, and sent only there"),
            "{said}"
        );
    }

    #[test]
    fn a_sub_agent_alone_counts_as_its_chat() {
        let (home, team) = (Home::new(), Team::start());
        home.repo("shop");
        home.chat("shop", 1, 1);
        home.sub_agent("shop", 1);
        let said = home.connect_at_a_terminal(&team, "\n");
        assert!(said.contains("This 1 chat is sent now"), "{said}");
        let log = ".claude/projects/shop/aaaaaaaa-1111-4111-8111-000000000001.jsonl";
        fs::remove_file(home.path(log)).unwrap();
        let said = home.connect_at_a_terminal(&team, "\n");
        assert!(
            said.contains("shop   1 chat\n\nThis 1 chat is sent now"),
            "{said}"
        );
    }

    #[test]
    #[ignore = "measures the time for 5000 chats"]
    fn thousands_of_chats_are_counted_quickly() {
        let (home, team) = (Home::new(), Team::start());
        for repo in 0..20 {
            home.repo(&format!("r{repo}"));
        }
        for number in 0..5000 {
            for message in 0..40 {
                home.chat(&format!("r{}", number % 20), number, message);
            }
        }
        let began = Instant::now();
        let said = home.connect_at_a_terminal(&team, "\n");
        let took = began.elapsed();
        eprintln!("{took:?}\n{said}");
        assert!(said.contains("These 5000 chats"), "{said}");
        assert!(took < Duration::from_secs(10), "{took:?}");
    }
}
