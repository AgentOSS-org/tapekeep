#[cfg(test)]
#[cfg(unix)]
mod ports;

#[cfg(test)]
#[cfg(unix)]
mod up_ctrl_c {
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, UdpSocket};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    fn signal(args: &[&str]) -> bool {
        Command::new("kill")
            .args(args)
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn is_alive(pid: &str) -> bool {
        signal(&["-0", pid.trim()])
    }

    fn soon(mut is_so: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(60);
        while !is_so() {
            if Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    fn text(out: &Output) -> String {
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    }

    struct Home {
        dir: tempfile::TempDir,
        port: u16,
        _held: UdpSocket,
    }

    impl Home {
        fn new() -> Self {
            let (port, held) = super::ports::reserve();
            let home = Self {
                dir: tempfile::tempdir().unwrap(),
                port,
                _held: held,
            };
            // why: a real service manager would start services for the person who runs the tests
            for (name, text) in [
                ("tapekeepd", include_str!("fake_tapekeepd.py")),
                ("systemctl", "#!/bin/sh\nexit 1\n"),
                ("launchctl", "#!/bin/sh\nexit 1\n"),
            ] {
                fs::write(home.path(name), text).unwrap();
                fs::set_permissions(home.path(name), fs::Permissions::from_mode(0o755)).unwrap();
            }
            home
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }

        fn state(&self, name: &str) -> PathBuf {
            self.path(".local/state/tapekeep").join(name)
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut command = Command::new(env!("CARGO_BIN_EXE_tapekeep"));
            command.args(args).env_clear();
            command.env("HOME", self.dir.path()).env("USER", "tester");
            let path = format!("{}:/usr/bin:/bin", self.dir.path().display());
            command.env("PATH", path);
            command
        }

        fn run(&self, args: &[&str]) -> String {
            let out = self.command(args).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", text(&out));
            text(&out)
        }

        fn up_command(&self, more: &[&str]) -> Command {
            let mut up = self.command(&["up", "--port", &self.port.to_string(), "--tapekeepd"]);
            up.arg(self.path("tapekeepd"));
            up.args(["--interval-secs", "1"]).args(more);
            up
        }

        fn up(&self, more: &[&str]) -> String {
            let out = self.up_command(more).output().unwrap();
            assert!(out.status.success(), "{}", text(&out));
            text(&out)
        }

        fn window(&self) -> Child {
            let mut watch = self
                .command(&["watch", "--interval-secs", "1"])
                .stdout(Stdio::null())
                .stderr(fs::File::create(self.path("said")).unwrap())
                .process_group(0)
                .spawn()
                .unwrap();
            let records = || self.run(&["status"]).contains("Recording        : yes");
            assert!(soon(records), "{:?}", watch.try_wait());
            watch
        }

        fn server(&self) -> String {
            fs::read_to_string(self.path(&format!("serving-{}", self.port))).unwrap()
        }

        fn watcher(&self) -> Option<String> {
            let text = fs::read_to_string(self.state("watcher.pid")).ok()?;
            Some(text.lines().next()?.to_string())
        }

        fn chat(&self, id: &str) {
            let file = self.path(&format!(".claude/projects/p/{id}.jsonl"));
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let line = json!({
                "type": "user", "uuid": id, "sessionId": id, "cwd": "/home/dev",
                "timestamp": "2026-12-20T10:00:00.000Z",
                "message": { "role": "user", "content": "hello" },
            });
            fs::write(file, format!("{line}\n")).unwrap();
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = self.command(&["down"]).output();
            let _ = fs::remove_file(self.path(&format!("serving-{}", self.port)));
        }
    }

    #[test]
    fn up_gives_the_prompt_back_and_records_until_down() {
        let home = Home::new();
        let shown = home.up(&[]);
        assert!(shown.contains("Recording: in the background"), "{shown}");
        let (server, watcher) = (home.server(), home.watcher().unwrap());
        assert!(is_alive(&server) && is_alive(&watcher));
        assert!(home.run(&["status"]).contains("Recording        : yes"));
        let units = [
            ".config/systemd/user/tapekeepd.service",
            "Library/LaunchAgents/org.agentoss.tapekeep.watch.plist",
        ];
        assert!(units.iter().all(|unit| !home.path(unit).exists()));

        assert!(!home.path("got-chats").exists());
        home.chat("later");
        assert!(soon(|| home.path("got-chats").exists()));

        let again: Value = serde_json::from_str(&home.up(&["--json"])).unwrap();
        assert_eq!(again["watcher_pid"].to_string(), watcher, "{again}");
        assert_eq!(again["recording_in_background"], true, "{again}");
        assert_eq!(home.watcher().unwrap(), watcher);

        let down: Value = serde_json::from_str(&home.run(&["down", "--json"])).unwrap();
        assert_eq!(down["stopped_watcher_pid"].to_string(), watcher, "{down}");
        assert_eq!(down["stopped_local_daemon_pid"].to_string(), server);
        assert_eq!(down["recording_in_another_window"], false, "{down}");
        assert!(soon(|| !is_alive(&server) && !is_alive(&watcher)));
        assert!(!home.state("watcher.pid").exists());
        assert!(home.run(&["status"]).contains("Recording        : no."));
        assert!(home.run(&["down"]).contains("No running Tapekeep"));

        home.up(&[]);
        assert_ne!(home.watcher().unwrap(), watcher);
    }

    #[test]
    fn once_leaves_the_server_and_no_recorder() {
        let home = Home::new();
        let shown = home.up(&["--once"]);
        assert!(
            shown.contains(
                "Recording: off (--once; local archive server stays running until `tapekeep down`)"
            ),
            "{shown}"
        );
        assert!(is_alive(&home.server()));
        assert!(!home.state("watcher.lock").exists());
        assert!(home.run(&["status"]).contains("Recording        : no."));
    }

    #[test]
    fn two_ups_at_once_leave_one_recorder() {
        let home = Home::new();
        home.up(&["--once"]);
        for _ in 0..3 {
            std::thread::scope(|s| {
                for _ in 0..3 {
                    s.spawn(|| home.up(&[]));
                }
            });
            assert!(soon(|| home.watcher().is_some_and(|pid| is_alive(&pid))));
            let log = fs::read_to_string(home.state("watcher.log")).unwrap_or_default();
            home.run(&["down"]);
            let status = home.run(&["status"]);
            assert!(status.contains("Recording        : no."), "{status}{log}");
        }
    }

    #[test]
    fn an_old_number_in_the_file_never_ends_another_program() {
        let home = Home::new();
        home.up(&[]);
        let watcher = home.watcher().unwrap();
        assert!(signal(&["-KILL", &watcher]));
        assert!(soon(|| !is_alive(&watcher)));
        let mut other = Command::new("sleep").arg("300").spawn().unwrap();
        fs::write(home.state("watcher.pid"), format!("{}\n1\n", other.id())).unwrap();
        assert!(!home.run(&["down"]).contains("Stopped recording"));
        assert!(!home.state("watcher.pid").exists());
        fs::write(home.state("watcher.pid"), format!("{}\n1\n", other.id())).unwrap();
        home.up(&[]);
        assert_ne!(home.watcher().unwrap(), other.id().to_string());
        home.run(&["down"]);
        let is_there = other.try_wait().unwrap().is_none();
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(is_there, "`down` ended a program that is not ours");
    }

    #[test]
    fn a_recorder_that_cannot_start_is_an_error_with_its_reason() {
        let home = Home::new();
        fs::create_dir_all(home.state("watcher.lock")).unwrap();
        let out = home.up_command(&["--json"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["completed"], false, "{answer}");
        assert_eq!(answer["watcher_pid"], Value::Null, "{answer}");
        assert!(answer["sign_in"]["password"].is_string(), "{answer}");
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(error["error"]["code"], "E_SERVICE_UNAVAILABLE", "{error}");
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains("NOT recorded"), "{message}");
        assert!(message.contains("directory"), "{message}");
        assert!(is_alive(&home.server()));
        fs::remove_dir(home.state("watcher.lock")).unwrap();
    }

    // why: the archive was gone and the open window went on, and nothing said so
    #[test]
    fn an_open_window_gets_no_second_recorder_and_down_names_it() {
        let home = Home::new();
        home.up(&["--once"]);
        let mut window = home.window();
        let shown = home.up(&[]);
        assert!(
            shown.contains("another Tapekeep is recording already"),
            "{shown}"
        );
        assert!(home.watcher().is_none());

        let first = home.run(&["down"]);
        let is_open = window.try_wait().unwrap().is_none();
        signal(&["-INT", "--", &format!("-{}", window.id())]);
        window.wait().unwrap();
        let second = home.run(&["down"]);
        assert!(is_open && first.contains("Stopped local tapekeepd"));
        assert!(first.contains("still open in another window"), "{first}");
        assert!(!second.contains("another window"), "{second}");
    }

    #[test]
    fn ctrl_c_stops_the_watcher_and_leaves_the_server_running() {
        let home = Home::new();
        home.up(&["--once"]);
        let mut window = home.window();
        assert!(signal(&["-INT", "--", &format!("-{}", window.id())]));
        assert!(window.wait().unwrap().success());
        let said = fs::read_to_string(home.path("said")).unwrap();
        assert!(said.contains("shutting down cleanly"), "{said}");
        assert!(is_alive(&home.server()), "Ctrl+C reached the server too");
    }

    #[test]
    fn ctrl_c_in_the_import_starts_no_recorder() {
        let home = Home::new();
        home.chat("first");
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let backend = home.path(&format!("backend-{}", home.port));
        fs::write(&backend, silent.local_addr().unwrap().port().to_string()).unwrap();
        let mut up = home
            .up_command(&[])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        // why: the archive takes the upload and never answers, so the import is still busy
        let _upload = silent.accept().unwrap();
        assert!(signal(&["-INT", "--", &format!("-{}", up.id())]));
        let said = BufReader::new(up.stderr.take().unwrap()).lines();
        let said: Vec<_> = said.map(Result::unwrap).collect();
        assert_eq!(up.wait().unwrap().code(), Some(130), "{said:?}");
        assert!(said.iter().any(|line| line.contains("Import stopped")));
        assert!(is_alive(&home.server()));
        assert!(home.watcher().is_none());
        fs::remove_file(backend).unwrap();
    }
}
