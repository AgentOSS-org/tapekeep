#[cfg(test)]
#[cfg(target_os = "linux")]
mod ports;

#[cfg(test)]
#[cfg(target_os = "linux")]
mod up_one_server {
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, UdpSocket};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::PathBuf;
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use tempfile::TempDir;

    const DAEMON: &str = include_str!("fake_tapekeepd.py");

    const SYSTEMCTL: &str = include_str!("fake_systemctl.sh");

    struct Home {
        dir: TempDir,
        ports: Vec<u16>,
        _reserved: Vec<UdpSocket>,
    }

    impl Home {
        fn new(ports: usize) -> Self {
            let dir = tempfile::Builder::new()
                .prefix("John Smith ")
                .tempdir()
                .unwrap();
            for (name, text) in [("tapekeepd", DAEMON), ("systemctl", SYSTEMCTL)] {
                let path = dir.path().join(name);
                fs::write(&path, text).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let (ports, reserved) = (0..ports).map(|_| super::ports::reserve()).unzip();
            Self {
                dir,
                ports,
                _reserved: reserved,
            }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }

        fn up(&self, args: &[&str]) -> Output {
            let daemon = self.path("tapekeepd");
            let mut all = vec!["up", "--once", "--tapekeepd", daemon.to_str().unwrap()];
            all.extend(args);
            self.run(&all)
        }

        fn install(&self, args: &[&str]) -> Output {
            let daemon = self.path("tapekeepd");
            let mut all = vec!["service", "install", "--with-local-daemon", "--tapekeepd"];
            all.push(daemon.to_str().unwrap());
            all.extend(args);
            self.run(&all)
        }

        fn run(&self, args: &[&str]) -> Output {
            self.command(args).output().unwrap()
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut command = Command::new(env!("CARGO_BIN_EXE_tapekeep"));
            command
                .args(args)
                .env_clear()
                .env("HOME", self.dir.path())
                .env("USER", "tester")
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", self.dir.path().display()),
                );
            command
        }

        fn starts(&self) -> usize {
            let starts = fs::read_to_string(self.path("starts")).unwrap_or_default();
            starts.lines().count()
        }

        fn wait_for_a_start(&self) {
            let end = Instant::now() + Duration::from_secs(20);
            while self.starts() == 0 {
                assert!(Instant::now() < end, "no server was started");
                thread::sleep(Duration::from_millis(20));
            }
        }

        fn up_on(&self, port: u16, more: &[&str]) -> String {
            let port = port.to_string();
            let mut args = vec!["--port", &port];
            args.extend(more);
            text_of_success(&self.up(&args))
        }

        fn record_on(&self, port: u16) -> String {
            text_of_success(&self.record(port, &[]))
        }

        fn record(&self, port: u16, more: &[&str]) -> Output {
            let (port, daemon) = (port.to_string(), self.path("tapekeepd"));
            let args = ["up", "--port", &port, "--tapekeepd"];
            self.run(&[&args[..], &[daemon.to_str().unwrap()], more].concat())
        }

        fn watch_unit(&self) -> PathBuf {
            self.path(".config/systemd/user/tapekeep-watch.service")
        }

        fn detached(&self) -> Option<String> {
            let file = self.path(".local/state/tapekeep/watcher.pid");
            Some(fs::read_to_string(file).ok()?.lines().next()?.to_string())
        }

        fn serving(&self) -> Vec<u16> {
            let is_serving = |port: &&u16| self.path(&format!("serving-{port}")).exists();
            self.ports.iter().filter(is_serving).copied().collect()
        }

        fn config(&self) -> String {
            fs::read_to_string(self.path(".config/tapekeep/config.toml")).unwrap()
        }

        fn stop_server(&self, port: u16) {
            fs::remove_file(self.path(&format!("serving-{port}"))).unwrap();
            listen(port);
        }

        fn server_file(&self) -> PathBuf {
            self.path(".local/state/tapekeep/local-archive.db.server")
        }

        fn server_pid(&self) -> String {
            let file = fs::read_to_string(self.server_file()).unwrap();
            file.lines().next().unwrap().to_string()
        }

        fn serve_by_hand(&self, port: u16) -> Child {
            Command::new(self.path("tapekeepd"))
                .arg("--db")
                .arg(self.path(".local/state/tapekeep/local-archive.db"))
                .args(["serve", "--listen", &format!("127.0.0.1:{port}")])
                .env("HOME", self.dir.path())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }

        fn wait_for_server(&self, port: u16) {
            let end = Instant::now() + Duration::from_secs(10);
            while !self.serving().contains(&port) {
                assert!(Instant::now() < end, "no server on {port}");
                thread::sleep(Duration::from_millis(20));
            }
        }

        fn unit(&self) -> String {
            fs::read_to_string(self.path(".config/systemd/user/tapekeepd.service"))
                .unwrap_or_default()
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let service = fs::read_to_string(self.path("watch.pid")).ok();
            for pid in service.into_iter().chain(self.detached()) {
                let _ = Command::new("kill")
                    .arg(pid.trim())
                    .stderr(Stdio::null())
                    .status();
            }
            for port in &self.ports {
                let _ = fs::remove_file(self.path(&format!("serving-{port}")));
            }
        }
    }

    // why: a program that another test starts holds a copy of every open socket for a moment, so a port just let go can still be taken
    fn listen(port: u16) -> TcpListener {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => return listener,
                Err(e) => assert!(Instant::now() < end, "port {port} did not become free: {e}"),
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    struct Stranger {
        port: u16,
        heads: Arc<Mutex<Vec<String>>>,
    }

    impl Stranger {
        fn start(port: u16, body: &'static str) -> Self {
            let listener = listen(port);
            let port = listener.local_addr().unwrap().port();
            let heads = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&heads);
            thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut head = [0; 4096];
                    let read = stream.read(&mut head).unwrap_or(0);
                    let head = String::from_utf8_lossy(&head[..read]).to_lowercase();
                    seen.lock().unwrap().push(head);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Self { port, heads }
        }

        fn assert_got_no_token(&self) {
            for head in self.heads.lock().unwrap().iter() {
                assert!(
                    !head.contains("authorization") && !head.contains("tk_"),
                    "{head}"
                );
            }
        }
    }

    const HEALTH: &str = r#"{"ok":true,"service":"tapekeepd","backend":"sqlite-wal"}"#;

    const WRONG_PROOF: &str = r#"{"ok":true,"service":"tapekeepd","backend":"sqlite-wal","proof":"0000000000000000000000000000000000000000000000000000000000000000"}"#;

    fn text(out: &Output) -> String {
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    }

    fn text_of_success(out: &Output) -> String {
        assert!(out.status.success(), "{}", text(out));
        text(out)
    }

    #[test]
    fn another_port_moves_the_server_and_plain_up_stays_there() {
        let home = Home::new(2);
        let (old, new) = (home.ports[0], home.ports[1]);
        assert!(!home.up_on(old, &[]).contains("Moved"));
        assert_eq!(home.serving(), [old]);
        let shown = home.up_on(new, &[]);
        assert!(
            shown.contains(&format!("Moved the server from http://127.0.0.1:{old}")),
            "{shown}"
        );
        assert_eq!(home.serving(), [new]);
        assert!(!text_of_success(&home.up(&[])).contains("Moved"));
        assert_eq!(home.serving(), [new]);
        assert_eq!(home.unit(), "");
    }

    #[test]
    fn up_keeps_the_namespace_of_its_archive() {
        let home = Home::new(1);
        home.up_on(home.ports[0], &[]);
        assert!(home.config().contains("namespace = \"local\"\n"));
        text_of_success(&home.run(&["init", "--allow-repo", "acme/api"]));
        assert!(home.config().contains("namespace = \"local\"\n"));
        text_of_success(&home.run(&["init", "--namespace", "team"]));
        text_of_success(&home.up(&[]));
        assert!(home.config().contains("namespace = \"team\"\n"));
    }

    #[test]
    fn two_ups_at_once_with_different_ports_leave_one_server() {
        for _ in 0..5 {
            let home = Home::new(3);
            home.up_on(home.ports[0], &[]);
            thread::scope(|s| {
                for port in &home.ports[1..] {
                    s.spawn(|| home.up_on(*port, &[]));
                }
            });
            assert_eq!(home.serving().len(), 1, "{:?}", home.serving());
        }
    }

    #[test]
    fn a_server_that_is_still_stopping_is_no_stranger() {
        for seconds in [0.1, 0.9] {
            let home = Home::new(1);
            let port = home.ports[0];
            home.up_on(port, &[]);
            fs::write(home.path("stops-slowly"), "").unwrap();
            let file = fs::read_to_string(home.server_file()).unwrap();
            let pid = file.lines().next().unwrap();
            let status = Command::new("kill").args(["-TERM", pid]).status().unwrap();
            assert!(status.success());
            thread::sleep(Duration::from_secs_f64(seconds));
            home.up_on(port, &[]);
            assert_eq!((home.serving(), home.starts()), (vec![port], 2));
        }
    }

    #[test]
    fn the_start_at_login_service_moves_too() {
        let home = Home::new(3);
        let [first, second, third] = home.ports[..] else {
            unreachable!()
        };
        home.record_on(first);
        assert_eq!(home.serving(), [first]);
        for (port, is_once) in [(second, false), (third, true)] {
            let shown = match is_once {
                true => home.up_on(port, &[]),
                false => home.record_on(port),
            };
            assert!(shown.contains("Moved the server"), "{shown}");
            assert_eq!(home.serving(), [port]);
            assert!(home.unit().contains(&format!("127.0.0.1:{port}\n")));
            assert!(home.path("service.pid").exists());
        }
    }

    #[test]
    fn json_stays_one_object_when_the_server_moves_or_is_replaced() {
        let home = Home::new(2);
        let (old, new) = (home.ports[0], home.ports[1]);
        fs::write(home.path("tapekeepd"), format!("{DAEMON}# old\n")).unwrap();
        home.up_on(old, &[]);
        let up = |port: u16| -> serde_json::Value {
            let out = home.up(&["--json", "--port", &port.to_string()]);
            assert!(out.status.success(), "{}", text(&out));
            serde_json::from_slice(&out.stdout).unwrap()
        };
        let moved = up(new);
        assert_eq!(
            moved["server"]["moved_from"],
            format!("http://127.0.0.1:{old}")
        );
        fs::write(home.path("tapekeepd"), DAEMON).unwrap();
        let replaced = up(new);
        assert_eq!(replaced["server"]["was_outdated"], true);
        assert_eq!(up(new)["server"]["was_outdated"], false);
    }

    #[test]
    fn json_of_a_background_start_is_one_object() {
        let home = Home::new(1);
        let port = home.ports[0].to_string();
        let daemon = home.path("tapekeepd");
        let daemon = daemon.to_str().unwrap();
        let args = ["up", "--json", "--port", &port, "--tapekeepd", daemon];
        let out = home.run(&args);
        assert!(out.status.success(), "{}", text(&out));
        let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["completed"], true);
        assert_eq!(answer["server"]["is_service"], true);
        assert_eq!(answer["services"].as_array().unwrap().len(), 2);
        assert_eq!(answer["recording_in_background"], true);
        assert_eq!(answer["watcher_pid"], serde_json::Value::Null);
        assert!(answer["sign_in"]["password"].is_string(), "{answer}");
    }

    #[test]
    fn the_service_takes_over_from_a_plain_up() {
        let home = Home::new(1);
        let port = home.ports[0];
        home.up_on(port, &[]);
        assert!(!home.path("service.pid").exists());
        home.record_on(port);
        assert_eq!(home.serving(), [port]);
        let service = fs::read_to_string(home.path("service.pid")).unwrap();
        let serving = fs::read_to_string(home.path(&format!("serving-{port}"))).unwrap();
        assert_eq!(serving.split_whitespace().next(), Some(service.trim()));
    }

    #[test]
    fn a_server_that_does_not_stop_is_named_and_nothing_else_starts() {
        let home = Home::new(2);
        let (old, new) = (home.ports[0], home.ports[1]);
        fs::write(home.path("stubborn"), "").unwrap();
        home.up_on(old, &[]);
        let config = fs::read_to_string(home.path(".config/tapekeep/config.toml")).unwrap();
        let start = Instant::now();
        let out = home.up(&["--port", &new.to_string()]);
        assert!(start.elapsed() < Duration::from_secs(40));
        assert!(!out.status.success());
        let shown = text(&out);
        assert!(
            shown.contains(&format!("http://127.0.0.1:{old}")),
            "{shown}"
        );
        assert!(shown.contains(&format!("up --port {old}")), "{shown}");
        assert_eq!(home.serving(), [old]);
        assert_eq!(
            fs::read_to_string(home.path(".config/tapekeep/config.toml")).unwrap(),
            config
        );
    }

    #[test]
    fn another_archive_keeps_its_server_and_its_port() {
        let home = Home::new(2);
        let (mine, other) = (home.ports[0], home.ports[1]);
        let other_db = home.path("other.db");
        let other_db = other_db.to_str().unwrap();
        home.record_on(mine);
        home.up_on(other, &["--db", other_db]);
        assert_eq!(home.serving(), [mine, other]);
        assert!(home.unit().contains(&format!("127.0.0.1:{mine}\n")));

        let out = home.up(&["--port", &other.to_string()]);
        assert!(!out.status.success());
        assert!(
            text(&out).contains("does not have this archive open"),
            "{}",
            text(&out)
        );
        assert_eq!(home.serving(), [mine, other]);
    }

    #[test]
    fn a_stranger_on_the_old_port_gets_no_token_and_blocks_nothing() {
        for body in ["{}", HEALTH, WRONG_PROOF] {
            let home = Home::new(2);
            let (old, new) = (home.ports[0], home.ports[1]);
            home.up_on(old, &[]);
            let status = text(&home.run(&["status"]));
            assert!(status.contains("Server Reachable : yes"), "{status}");
            home.stop_server(old);
            let stranger = Stranger::start(old, body);
            let status = text(&home.run(&["status"]));
            assert!(status.contains("Server Reachable : no"), "{status}");
            for args in [
                &["search", "x"][..],
                &["stats"],
                &["watch", "--once"],
                &["connect", "--no-service", "--all-repos"],
                &[
                    "connect",
                    "--read-token",
                    "tk_rd_new",
                    "--no-service",
                    "--all-repos",
                ],
            ] {
                let shown = text(&home.run(args));
                assert!(!shown.contains("tk_"), "{shown}");
            }
            let refused = home.up(&[]);
            assert!(!refused.status.success());
            assert!(
                text(&refused).contains(&format!("using port {old}")),
                "{}",
                text(&refused)
            );
            assert_eq!(home.serving(), [0_u16; 0]);

            let shown = home.up_on(new, &[]);
            assert!(!shown.contains("Moved"), "{shown}");
            assert_eq!(home.serving(), [new]);
            assert!(home.config().contains(&format!("127.0.0.1:{new}\"")));
            assert_eq!(stranger.port, old);
            stranger.assert_got_no_token();
        }
    }

    #[test]
    fn a_stranger_on_the_new_port_is_refused_and_the_server_stays() {
        for body in ["{}", HEALTH, WRONG_PROOF] {
            let home = Home::new(1);
            let old = home.ports[0];
            home.up_on(old, &[]);
            let config = home.config();
            let stranger = Stranger::start(0, body);
            let out = home.up(&["--port", &stranger.port.to_string()]);
            assert!(!out.status.success(), "{}", text(&out));
            assert_eq!(home.serving(), [old]);
            assert_eq!(home.config(), config);
            stranger.assert_got_no_token();
        }
    }

    #[test]
    fn an_old_server_file_never_stops_another_program() {
        let home = Home::new(3);
        let [first, other, new] = home.ports[..] else {
            unreachable!()
        };
        let other_db = home.path("other.db");
        home.up_on(other, &["--db", other_db.to_str().unwrap()]);
        let other_pid = fs::read_to_string(home.path(&format!("serving-{other}"))).unwrap();
        home.up_on(first, &[]);
        let ours = fs::read_to_string(home.server_file()).unwrap();
        home.stop_server(first);
        let mut sleeper = Command::new("sleep").arg("60").spawn().unwrap();
        for (pid, port) in [(other_pid, other), (sleeper.id().to_string(), first)] {
            let key = ours.lines().nth(2).unwrap();
            let old = format!("{pid}\n127.0.0.1:{port}\n{key}\nhand\n");
            fs::write(home.server_file(), &old).unwrap();
            home.run(&["down"]);
            fs::write(home.server_file(), &old).unwrap();
            let next = if port == first { new } else { first };
            home.up_on(next, &[]);
            assert_eq!(home.serving().len(), 2);
            assert!(home.serving().contains(&other) && home.serving().contains(&next));
            home.stop_server(next);
        }
        assert!(sleeper.try_wait().unwrap().is_none());
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        home.up_on(first, &[]);
        text_of_success(&home.run(&["down"]));
        assert_eq!(home.serving(), [other]);
    }

    #[test]
    fn a_server_started_by_hand_is_used_and_moved() {
        let home = Home::new(2);
        let (old, new) = (home.ports[0], home.ports[1]);
        home.up_on(old, &[]);
        home.stop_server(old);
        let mut by_hand = home.serve_by_hand(old);
        home.wait_for_server(old);
        text_of_success(&home.up(&[]));
        assert_eq!(home.serving(), [old]);
        assert!(home.up_on(new, &[]).contains("Moved the server"));
        assert_eq!(home.serving(), [new]);
        by_hand.wait().unwrap();
    }

    const RESTARTED: &str = "Restarted tapekeepd to match this version of Tapekeep.";

    #[test]
    fn up_replaces_a_server_of_another_version() {
        let without_hash = DAEMON.replace(", \"binary_sha256\": PROGRAM", "");
        assert_ne!(without_hash, DAEMON);
        for old in [format!("{DAEMON}# old\n"), without_hash] {
            let home = Home::new(1);
            let port = home.ports[0];
            fs::write(home.path("tapekeepd"), old).unwrap();
            assert!(!home.up_on(port, &[]).contains("Restarted"));
            let before = home.server_pid();
            fs::write(home.path("tapekeepd"), DAEMON).unwrap();
            let shown = home.up_on(port, &[]);
            assert!(shown.contains(RESTARTED), "{shown}");
            assert!(!shown.contains("no longer apply"), "{shown}");
            let after = home.server_pid();
            assert_ne!(before, after);
            assert!(!home.up_on(port, &[]).contains("Restarted"));
            assert_eq!((home.server_pid(), home.starts()), (after, 2));
            assert_eq!(home.unit(), "");
        }
    }

    #[test]
    fn up_restarts_the_service_of_another_version() {
        let home = Home::new(1);
        let port = home.ports[0];
        fs::write(home.path("tapekeepd"), format!("{DAEMON}# old\n")).unwrap();
        home.record_on(port);
        let before = home.server_pid();
        fs::write(home.path("tapekeepd"), DAEMON).unwrap();
        let shown = home.up_on(port, &[]);
        assert!(shown.contains(RESTARTED), "{shown}");
        let after = home.server_pid();
        assert_ne!(before, after);
        let service = fs::read_to_string(home.path("service.pid")).unwrap();
        assert_eq!(service.trim(), after);
        assert!(!home.up_on(port, &[]).contains("Restarted"));
        assert_eq!((home.server_pid(), home.starts()), (after, 2));
    }

    #[test]
    fn up_says_that_the_options_of_a_replaced_server_are_gone() {
        let home = Home::new(1);
        let port = home.ports[0];
        home.up_on(port, &[]);
        home.stop_server(port);
        fs::write(home.path("tapekeepd"), format!("{DAEMON}# old\n")).unwrap();
        let mut by_hand = home.serve_by_hand(port);
        home.wait_for_server(port);
        fs::write(home.path("tapekeepd"), DAEMON).unwrap();
        let shown = home.up_on(port, &[]);
        assert!(shown.contains(RESTARTED), "{shown}");
        assert!(shown.contains("no longer apply"), "{shown}");
        assert_eq!(home.serving(), [port]);
        by_hand.wait().unwrap();
    }

    #[test]
    fn an_old_server_that_does_not_stop_is_named() {
        let home = Home::new(1);
        let port = home.ports[0];
        fs::write(home.path("tapekeepd"), format!("{DAEMON}# old\n")).unwrap();
        fs::write(home.path("stubborn"), "").unwrap();
        home.up_on(port, &[]);
        let pid = home.server_pid();
        fs::write(home.path("tapekeepd"), DAEMON).unwrap();
        let out = home.up(&["--port", &port.to_string()]);
        let shown = text(&out);
        assert_eq!(out.status.code(), Some(2), "{shown}");
        assert!(shown.contains("it did not stop"), "{shown}");
        assert!(shown.contains(&format!("(process {pid})")), "{shown}");
        assert_eq!((home.server_pid(), home.starts()), (pid, 1));
    }

    #[test]
    fn a_broken_redact_toml_is_named_with_the_reason() {
        let home = Home::new(1);
        home.up_on(home.ports[0], &[]);
        let policy = home.path(".config/tapekeep/redact.toml");
        for (broken, reason) in [
            ("scrub_emails = \n", "line 1"),
            (
                "[[custom_rule]]\nid = \"a\"\npattern = \"b\"\n",
                "custom_rule",
            ),
            ("[[custom_rules]]\nid = \"a\"\npattern = \"\"\n", "pattern"),
        ] {
            fs::write(&policy, broken).unwrap();
            let outs = [
                home.up(&[]),
                home.run(&["audit"]),
                home.run(&["preview"]),
                home.run(&["ingest"]),
            ];
            for out in outs {
                let shown = text(&out);
                assert_eq!(out.status.code(), Some(2), "{shown}");
                assert!(shown.contains("E_INVALID_INPUT"), "{shown}");
                assert!(shown.contains(policy.to_str().unwrap()), "{shown}");
                assert!(shown.contains(reason), "{shown}");
                assert!(!shown.contains("server URL"), "{shown}");
            }
        }
    }

    #[test]
    fn a_server_that_was_still_starting_does_not_become_a_second_one() {
        let home = Home::new(2);
        let (old, new) = (home.ports[0], home.ports[1]);
        home.up_on(old, &[]);
        home.stop_server(old);
        fs::write(home.path("upgrade"), "Upgrading the archive: now\n1\n").unwrap();
        let mut left_over = home.serve_by_hand(old);
        thread::sleep(Duration::from_millis(300));
        home.up_on(new, &[]);
        assert_eq!(home.serving(), [new]);
        left_over.wait().unwrap();
    }

    #[test]
    fn a_folder_that_cannot_lock_still_has_one_server() {
        let home = Home::new(2);
        let (old, new) = (home.ports[0], home.ports[1]);
        let state = home.path(".local/state/tapekeep");
        fs::create_dir_all(&state).unwrap();
        let lock = state.join("local-archive.db.server.lock");
        std::os::unix::fs::symlink(&lock, &lock).unwrap();
        home.up_on(old, &[]);
        assert!(home.up_on(new, &[]).contains("Moved the server"));
        assert_eq!(home.serving(), [new]);
        home.up_on(old, &[]);
        assert_eq!(home.serving(), [old]);
        text_of_success(&home.run(&["down"]));
        assert_eq!(home.serving(), [0_u16; 0]);
        drop(listen(old));
    }

    #[test]
    fn an_up_that_cannot_recognize_its_server_leaves_none_running() {
        let home = Home::new(1);
        let port = home.ports[0];
        fs::write(home.path("no-server-file"), "").unwrap();
        let out = home.up(&["--port", &port.to_string()]);
        assert!(!out.status.success(), "{}", text(&out));
        assert!(
            text(&out).contains("local-archive.db.server"),
            "{}",
            text(&out)
        );
        assert_eq!(home.serving(), [0_u16; 0]);
        fs::remove_file(home.path("no-server-file")).unwrap();
        home.up_on(port, &[]);
        assert_eq!(home.serving(), [port]);
        fs::write(home.server_file(), "damaged").unwrap();
        let out = home.up(&[]);
        assert!(
            text(&out).contains("does not say which one"),
            "{}",
            text(&out)
        );
        assert_eq!(home.serving(), [port]);
    }

    #[test]
    fn an_answer_without_end_is_not_read_to_its_end() {
        let home = Home::new(1);
        let port = home.ports[0];
        home.up_on(port, &[]);
        let ours = fs::read_to_string(home.server_file()).unwrap();
        home.stop_server(port);
        fs::write(home.server_file(), ours).unwrap();
        let lock = home.server_file().with_extension("server.lock");
        let held = fs::File::create(lock).unwrap();
        held.lock().unwrap();
        let listener = listen(port);
        let sent = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            let part = [b'x'; 1 << 16];
            (0..1000)
                .take_while(|_| stream.write_all(&part).is_ok())
                .count()
        });
        assert!(!home.run(&["stats"]).status.success());
        assert!(sent.join().unwrap() < 1000);
    }

    #[test]
    fn a_silent_server_is_named_by_down() {
        let home = Home::new(1);
        home.up_on(home.ports[0], &[]);
        let serving = home.path(&format!("serving-{}", home.ports[0]));
        let pid = fs::read_to_string(serving).unwrap();
        let signal = |name: &str| {
            Command::new("kill")
                .args([name, pid.as_str()])
                .status()
                .unwrap()
        };
        signal("-STOP");
        let out = home.run(&["down"]);
        signal("-CONT");
        assert!(!out.status.success());
        assert!(
            text(&out).contains(&format!("process {pid}")),
            "{}",
            text(&out)
        );
        text_of_success(&home.run(&["down"]));
        assert_eq!(home.serving(), [0_u16; 0]);
    }

    #[test]
    fn service_install_moves_the_server_and_the_saved_address() {
        for is_once in [false, true] {
            let home = Home::new(2);
            let (old, new) = (home.ports[0], home.ports[1]);
            match is_once {
                true => home.up_on(old, &[]),
                false => home.record_on(old),
            };
            let new_port = new.to_string();
            let shown = text_of_success(&home.install(&["--enable", "--port", &new_port]));
            assert!(shown.contains("Moved the server"), "{shown}");
            assert_eq!(home.serving(), [new]);
            assert!(home.unit().contains(&format!("127.0.0.1:{new}\n")));
            assert!(home.config().contains(&format!("127.0.0.1:{new}\"")));

            let again = text_of_success(&home.install(&["--enable"]));
            assert!(!again.contains("Moved"), "{again}");
            assert_eq!(home.serving(), [new]);
        }
    }

    #[test]
    fn service_install_without_enable_does_not_change_the_port() {
        let home = Home::new(2);
        let (old, new) = (home.ports[0], home.ports[1]);
        home.record_on(old);
        let (unit, config) = (home.unit(), home.config());
        let out = home.install(&["--port", &new.to_string()]);
        assert!(!out.status.success());
        assert!(text(&out).contains("--enable"), "{}", text(&out));
        assert_eq!((home.unit(), home.config()), (unit, config));
        assert_eq!(home.serving(), [old]);

        text_of_success(&home.install(&[]));
        assert!(home.unit().contains(&format!("127.0.0.1:{old}\n")));
    }

    #[test]
    fn service_install_moves_the_local_server_while_a_team_server_is_saved() {
        let home = Home::new(3);
        let [old, new, other] = home.ports[..] else {
            unreachable!()
        };
        home.record_on(old);
        let team: String = home
            .config()
            .lines()
            .filter(|l| !l.starts_with("local_archive") && !l.starts_with("read_token"))
            .map(|l| match l.split(" = ").next() {
                Some("server_url") => "server_url = \"https://team.invalid\"\n".into(),
                Some("namespace") => "namespace = \"team\"\n".into(),
                _ => format!("{l}\n"),
            })
            .collect();
        fs::write(home.path(".config/tapekeep/config.toml"), &team).unwrap();
        let shown = text_of_success(&home.install(&["--enable", "--port", &new.to_string()]));
        assert!(shown.contains("Moved the server"), "{shown}");
        assert_eq!(home.serving(), [new]);
        assert_eq!(home.config(), team);

        let stranger = Stranger::start(other, HEALTH);
        let out = home.install(&["--enable", "--port", &other.to_string()]);
        assert!(!out.status.success());
        assert!(text(&out).contains("service install"), "{}", text(&out));
        assert_eq!(home.serving(), [new]);
        assert_eq!(home.config(), team);
        stranger.assert_got_no_token();
    }

    #[test]
    fn service_install_never_sends_a_token_to_a_stranger() {
        for body in ["{}", HEALTH, WRONG_PROOF] {
            let home = Home::new(2);
            let (old, new) = (home.ports[0], home.ports[1]);
            home.up_on(old, &[]);
            let stranger = Stranger::start(0, body);
            let out = home.install(&["--enable", "--port", &stranger.port.to_string()]);
            assert!(!out.status.success(), "{}", text(&out));
            assert_eq!(home.serving(), [old]);
            stranger.assert_got_no_token();

            home.stop_server(old);
            let stranger = Stranger::start(old, body);
            text_of_success(&home.install(&["--enable", "--port", &new.to_string()]));
            assert_eq!(home.serving(), [new]);
            stranger.assert_got_no_token();
        }
    }

    #[test]
    fn service_install_as_the_first_command_makes_an_archive_that_up_can_use() {
        let home = Home::new(1);
        let port = home.ports[0].to_string();
        let shown = text_of_success(&home.install(&["--enable", "--port", &port]));
        assert!(shown.contains("password"), "{shown}");
        assert_eq!(home.serving(), home.ports);
        let shown = text_of_success(&home.up(&[]));
        assert!(
            !shown.contains("password") && !shown.contains("Moved"),
            "{shown}"
        );
        assert_eq!(home.serving(), home.ports);
    }

    const STILL_STARTING: &str = "still starting";

    #[test]
    fn up_waits_for_a_slow_server_and_says_so_once() {
        let home = Home::new(1);
        fs::write(home.path("slow"), "7\n").unwrap();
        let shown = home.up_on(home.ports[0], &[]);
        assert_eq!(shown.matches(STILL_STARTING).count(), 1, "{shown}");
        assert_eq!((home.serving(), home.starts()), (home.ports.clone(), 1));
    }

    #[test]
    fn a_server_that_ends_late_still_gives_its_reason() {
        let home = Home::new(1);
        fs::write(home.path("slow"), "6\nmade-up reason").unwrap();
        let start = Instant::now();
        let out = home.up(&["--port", &home.ports[0].to_string()]);
        assert!(start.elapsed() < Duration::from_secs(40));
        assert!(!out.status.success());
        assert!(text(&out).contains("made-up reason"), "{}", text(&out));
    }

    #[test]
    fn a_slow_service_gets_no_second_server_beside_it() {
        for (name, notes) in [
            ("slow", "7\n"),
            ("upgrade", "Upgrading the archive: now\n7\n"),
        ] {
            let home = Home::new(1);
            fs::write(home.path(name), notes).unwrap();
            let shown = home.record_on(home.ports[0]);
            let is_upgrade = name == "upgrade";
            assert_eq!(shown.contains(STILL_STARTING), !is_upgrade, "{shown}");
            assert_eq!(shown.contains("is upgraded"), is_upgrade, "{shown}");
            assert_eq!((home.serving(), home.starts()), (home.ports.clone(), 1));
        }
    }

    #[test]
    fn a_service_that_ends_is_noticed_and_the_reason_is_shown() {
        let home = Home::new(1);
        fs::write(home.path("slow"), "0\nmade-up reason").unwrap();
        let out = home.record(home.ports[0], &[]);
        let shown = text(&out);
        assert!(!out.status.success(), "{shown}");
        assert!(shown.contains("background service ended"), "{shown}");
        assert!(shown.contains("made-up reason"), "{shown}");
        assert!(!shown.contains(STILL_STARTING), "{shown}");
    }

    #[test]
    fn up_works_after_one_that_was_interrupted_while_it_waited() {
        let home = Home::new(1);
        let port = home.ports[0].to_string();
        let daemon = home.path("tapekeepd");
        let args = [
            "up",
            "--port",
            &port,
            "--tapekeepd",
            daemon.to_str().unwrap(),
        ];
        fs::write(home.path("slow"), "7\n").unwrap();
        // why: `up` prints the password it made, and our test logs are public
        let mut first = home
            .command(&args)
            .process_group(0)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        home.wait_for_a_start();
        let group = format!("-{}", first.id());
        // why: programs started in the background ignore Ctrl+C, and a gate can start this test there
        let sent = Command::new("kill").args(["-TERM", "--", &group]).status();
        assert!(sent.unwrap().success());
        let end = Instant::now() + Duration::from_secs(5);
        while first.try_wait().unwrap().is_none() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        let _ = first.kill();
        assert_eq!(first.wait().unwrap().signal(), Some(15));
        home.up_on(home.ports[0], &[]);
        assert_eq!(home.serving(), home.ports);
    }

    #[test]
    fn a_second_up_waits_for_the_first_and_uses_its_server() {
        let home = Home::new(1);
        fs::write(home.path("slow"), "7\n").unwrap();
        thread::scope(|s| {
            let first = s.spawn(|| home.up_on(home.ports[0], &[]));
            home.wait_for_a_start();
            let shown = home.up_on(home.ports[0], &[]);
            assert!(shown.contains("Waiting for it"), "{shown}");
            first.join().unwrap();
        });
        assert_eq!((home.serving(), home.starts()), (home.ports.clone(), 1));
    }

    #[test]
    fn down_says_when_a_stopped_service_starts_again() {
        for is_service in [true, false] {
            let home = Home::new(1);
            match is_service {
                true => home.record_on(home.ports[0]),
                false => home.up_on(home.ports[0], &[]),
            };
            let shown = text_of_success(&home.run(&["down"]));
            assert_eq!(shown.contains("at your next login"), is_service, "{shown}");
            assert_eq!(home.serving(), [0_u16; 0]);
        }
    }

    const NO_ANSWER: &str = "service manager doesn't answer";

    impl Home {
        fn silence_the_service_manager(&self) {
            let text = "#!/bin/sh\necho \"$*\" >> \"$HOME/asked\"\nexec sleep 60\n";
            fs::write(self.path("systemctl"), text).unwrap();
        }

        fn asked_once(&self) {
            let asked = fs::read_to_string(self.path("asked")).unwrap();
            assert_eq!(asked.lines().count(), 1, "{asked}");
            fs::remove_file(self.path("asked")).unwrap();
        }
    }

    #[test]
    fn a_silent_service_manager_leaves_nothing_half_done() {
        let home = Home::new(1);
        home.silence_the_service_manager();
        let out = home.run(&["service", "install", "--enable", "--with-local-daemon"]);
        let shown = text(&out);
        assert!(!out.status.success(), "{shown}");
        assert!(shown.contains(NO_ANSWER), "{shown}");
        assert!(shown.contains("Run `tapekeep up` instead"), "{shown}");
        home.asked_once();
        assert!(!home.path(".config").exists() && !home.path(".local").exists());
        assert_eq!(home.starts(), 0);

        let shown = home.record_on(home.ports[0]);
        assert!(shown.contains("Recording: in the background"), "{shown}");
        assert!(home.detached().is_some());
        assert!(!home.path(".config/systemd").exists());
        home.asked_once();
        home.up_on(home.ports[0], &[]);
        assert!(!home.path("asked").exists());
    }

    #[test]
    fn a_silent_service_manager_does_not_stop_down_or_a_new_port() {
        let home = Home::new(2);
        let (old, new) = (home.ports[0], home.ports[1]);
        home.record_on(old);
        home.silence_the_service_manager();
        home.up_on(new, &[]);
        home.asked_once();
        assert_eq!(home.serving(), [new]);
        assert!(home.unit().contains(&format!("127.0.0.1:{new}")));

        let shown = text_of_success(&home.run(&["down"]));
        assert!(
            shown.contains(NO_ANSWER) && shown.contains("next login"),
            "{shown}"
        );
        home.asked_once();
        assert!(home.serving().is_empty());

        let shown = text_of_success(&home.run(&["service", "uninstall"]));
        assert!(shown.contains(NO_ANSWER), "{shown}");
        assert_eq!(home.unit(), "");
    }

    fn with_stub(home: &Home, name: &str, text: &str) {
        let path = home.path(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn up_records_without_services_where_they_do_not_work() {
        let only_the_server = SYSTEMCTL.replace(
            "enable)",
            "enable) [ \"$pid\" = \"$HOME/watch.pid\" ] && exit 1;",
        );
        let ends_at_once = SYSTEMCTL.replace(
            "start() {",
            "start() {\n case \"$pid\" in *watch*) return ;; esac",
        );
        assert!(only_the_server != SYSTEMCTL && ends_at_once != SYSTEMCTL);
        for (stub, is_service) in [
            ("#!/bin/sh\nexit 1\n", false),
            (&only_the_server, true),
            (&ends_at_once, true),
        ] {
            let home = Home::new(1);
            with_stub(&home, "systemctl", stub);
            let shown = home.record_on(home.ports[0]);
            assert!(
                shown.contains("Recording: in the background, pid"),
                "{shown}"
            );
            let is_alive = Command::new("kill")
                .args(["-0", &home.detached().unwrap()])
                .status();
            assert!(is_alive.unwrap().success());
            assert!(!home.watch_unit().exists());
            assert_eq!(!home.unit().is_empty(), is_service, "{shown}");
            assert_eq!(home.serving(), home.ports);
            let shown = text_of_success(&home.run(&["down"]));
            assert!(shown.contains("Stopped recording"), "{shown}");
            assert!(home.detached().is_none() && home.serving().is_empty());
        }
    }

    #[test]
    fn a_folder_that_takes_no_service_file_does_not_stop_up() {
        let home = Home::new(1);
        fs::create_dir_all(home.path(".config")).unwrap();
        fs::write(home.path(".config/systemd"), "not a folder").unwrap();
        home.record_on(home.ports[0]);
        assert!(home.detached().is_some());
    }

    #[test]
    fn a_second_tapekeep_leaves_the_services_of_the_first_alone() {
        let home = Home::new(3);
        let [first, second, third] = home.ports[..] else {
            unreachable!()
        };
        home.record_on(first);
        let units = || (home.unit(), fs::read_to_string(home.watch_unit()).unwrap());
        let before = units();
        let other_db = home.path("other.db");
        home.record(second, &["--db", other_db.to_str().unwrap()]);
        assert_eq!(home.serving(), [first, second]);
        assert_eq!(units(), before);

        let (config, state) = (home.path("own/config"), home.path("own/state"));
        let folders = [
            "--config-dir",
            config.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ];
        text_of_success(&home.record(third, &folders));
        assert_eq!(home.serving(), [first, second, third]);
        assert_eq!(units(), before);
        assert!(!home.path("own/systemd").exists());
        text_of_success(&home.run(&[&["down"][..], &folders].concat()));
        assert_eq!(home.serving(), [first, second]);
        assert!(!state.join("watcher.pid").exists());
    }

    #[test]
    fn a_plain_up_after_the_services_run_changes_nothing() {
        let home = Home::new(1);
        home.record_on(home.ports[0]);
        let pids =
            || ["service.pid", "watch.pid"].map(|p| fs::read_to_string(home.path(p)).unwrap());
        let before = pids();
        let shown = home.record_on(home.ports[0]);
        assert!(
            shown.contains("in the background, by user service"),
            "{shown}"
        );
        assert_eq!(pids(), before);
        assert!(home.detached().is_none());
    }

    #[test]
    fn status_and_doctor_say_whether_something_records() {
        let home = Home::new(1);
        home.up_on(home.ports[0], &[]);
        let ask = |command: &str| text_of_success(&home.run(&[command]));
        for command in ["status", "doctor"] {
            let shown = ask(command);
            assert!(shown.contains("Recording        : no."), "{shown}");
            assert!(shown.contains("`tapekeep up` saves what is new"), "{shown}");
        }
        let lock = fs::File::options()
            .write(true)
            .open(home.path(".local/state/tapekeep/collector.lock"))
            .unwrap();
        lock.lock().unwrap();
        for command in ["status", "doctor"] {
            assert!(ask(command).contains("Recording        : yes\n"));
            let json = text_of_success(&home.run(&[command, "--json"]));
            assert!(json.contains("\"recording\": true"), "{json}");
        }
    }

    #[test]
    fn up_in_the_background_says_once_that_a_logout_stops_it() {
        for (linger, is_told) in [("no", 1), ("yes", 0)] {
            let home = Home::new(1);
            let stub = format!(
                "#!/bin/sh\n[ \"$*\" = \"show-user tester --property=Linger\" ] && echo Linger={linger}\n"
            );
            with_stub(&home, "loginctl", &stub);
            let shown = home.record_on(home.ports[0]);
            let told = shown.matches("loginctl enable-linger").count();
            assert_eq!(told, is_told, "{shown}");
            let shown = home.up_on(home.ports[0], &[]);
            assert!(!shown.contains("enable-linger"), "{shown}");
        }
    }

    #[test]
    fn down_needs_no_program_to_stop_the_server() {
        let home = Home::new(1);
        home.up_on(home.ports[0], &[]);
        let nowhere = home.path("empty");
        let out = home.command(&["down"]).env("PATH", nowhere).output();
        text_of_success(&out.unwrap());
        assert_eq!(home.serving(), [0_u16; 0]);
    }

    #[test]
    fn an_open_window_ends_when_tapekeep_is_uninstalled_and_says_why() {
        let home = Home::new(1);
        let program = home.path("tapekeep");
        // why: if this test held the copy open for writing, a program started beside it would too, and "text file busy" stops the start
        let copied = Command::new("cp")
            .arg(env!("CARGO_BIN_EXE_tapekeep"))
            .arg(&program)
            .status();
        assert!(copied.unwrap().success());
        home.up_on(home.ports[0], &[]);
        let open = home.command(&[]);
        let mut window = Command::new(&program);
        let variables = open.get_envs().filter_map(|(k, v)| Some((k, v?)));
        window
            .env_clear()
            .envs(variables)
            .args(["watch", "--interval-secs", "1"]);
        window.stdout(Stdio::null()).stderr(Stdio::piped());
        let mut window = window.spawn().unwrap();
        thread::sleep(Duration::from_secs(2));
        fs::remove_file(program).unwrap();
        thread::sleep(Duration::from_secs(5));
        let pid = window.id().to_string();
        let is_open = Command::new("kill").args(["-0", &pid]).status();
        assert!(is_open.unwrap().success(), "its server still runs");
        text_of_success(&home.run(&["down"]));
        let end = Instant::now() + Duration::from_secs(30);
        while window.try_wait().unwrap().is_none() && Instant::now() < end {
            thread::sleep(Duration::from_millis(100));
        }
        let _ = window.kill();
        let out = window.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(
            text(&out).contains("Tapekeep was uninstalled"),
            "{}",
            text(&out)
        );
    }
}
