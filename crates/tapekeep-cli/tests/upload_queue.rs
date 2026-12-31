#[cfg(test)]
#[cfg(unix)]
mod ports;

#[cfg(test)]
mod upload_queue {
    use std::collections::BTreeMap;
    use std::fs::{self, OpenOptions};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime};

    use serde_json::json;
    use tapekeep_schema::{BatchEnvelope, zstd_decompress_bounded};
    use tapekeep_spool::{Collector, Limits};
    use tempfile::TempDir;

    struct Archive {
        events: BTreeMap<String, (i64, String)>,
        order: Vec<String>,
        repeats: u64,
        max_unpacked: usize,
        refuse_text: Option<&'static str>,
        token_ok: bool,
        beats: Vec<(String, serde_json::Value)>,
        knows_beats: bool,
    }

    #[derive(Clone)]
    struct Server {
        url: String,
        archive: Arc<Mutex<Archive>>,
    }

    impl Server {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let archive = Arc::new(Mutex::new(Archive {
                events: BTreeMap::new(),
                order: Vec::new(),
                repeats: 0,
                max_unpacked: 10 << 20,
                refuse_text: None,
                token_ok: true,
                beats: Vec::new(),
                knows_beats: true,
            }));
            let shared = Arc::clone(&archive);
            thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let shared = Arc::clone(&shared);
                    thread::spawn(move || answer(stream, &shared));
                }
            });
            Self { url, archive }
        }

        fn count(&self) -> usize {
            self.archive.lock().unwrap().events.len()
        }

        fn wait_for(&self, events: usize, limit: Duration) {
            let end = Instant::now() + limit;
            while self.count() < events && Instant::now() < end {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn answer(stream: TcpStream, archive: &Mutex<Archive>) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut stream = stream;
        loop {
            let mut length = 0usize;
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
                head.push_str(&line);
            }
            let mut body = vec![0u8; length];
            if reader.read_exact(&mut body).is_err() {
                return;
            }
            let (code, reply) = if head.starts_with("POST /v1/ingest/batches") {
                ingest(&body, &mut archive.lock().unwrap())
            } else if head.starts_with("POST /v1/collector/heartbeat") {
                let mut archive = archive.lock().unwrap();
                archive
                    .beats
                    .push((head.clone(), serde_json::from_slice(&body).unwrap()));
                if archive.knows_beats {
                    (
                        200,
                        json!({ "ok": true, "server_time": "2026-12-20T10:00:00Z" }),
                    )
                } else {
                    (404, json!({ "error": { "message": "no such page" } }))
                }
            } else {
                (200, json!({ "ok": true }))
            };
            let reply = reply.to_string();
            let sent = write!(
                stream,
                "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{reply}",
                reply.len()
            );
            if sent.is_err() {
                return;
            }
        }
    }

    fn ingest(body: &[u8], archive: &mut Archive) -> (u16, serde_json::Value) {
        if !archive.token_ok {
            return (401, json!({ "error": { "message": "unknown token" } }));
        }
        let Ok(raw) = zstd_decompress_bounded(body, archive.max_unpacked, usize::MAX) else {
            return (413, json!({ "error": "too large" }));
        };
        let batch: BatchEnvelope = serde_json::from_slice(&raw).unwrap();
        let refused = |text: &str| {
            batch
                .events
                .iter()
                .any(|e| e.raw_verbatim_json.contains(text))
        };
        if archive.refuse_text.is_some_and(refused) {
            return (
                422,
                json!({ "error": { "message": "looks_like_a_secret" } }),
            );
        }
        for e in batch.events {
            let name = e.text_body.split(' ').next_back().unwrap_or_default();
            if archive.order.last().is_none_or(|last| last != name) {
                archive.order.push(name.into());
            }
            let saved = (e.seq_num, e.text_body);
            if archive.events.insert(e.event_uid, saved).is_some() {
                archive.repeats += 1;
            }
        }
        (
            200,
            json!({ "batch_idempotency_key": "", "accepted": 0, "deduplicated": 0, "batch_replayed": false }),
        )
    }

    struct Home(TempDir);

    #[cfg(unix)]
    struct StopServers(std::path::PathBuf);

    #[cfg(unix)]
    impl Drop for StopServers {
        fn drop(&mut self) {
            for file in fs::read_dir(&self.0).into_iter().flatten().flatten() {
                if file.file_name().to_string_lossy().starts_with("serving-") {
                    let _ = fs::remove_file(file.path());
                }
            }
        }
    }

    impl Home {
        fn new(server: &Server) -> Self {
            let home = Self(tempfile::tempdir().unwrap());
            let out = home.run(&["--url", &server.url, "--token", "tk_ing_test", "login"]);
            assert!(out.status.success(), "{}", text(&out));
            home
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_tapekeep"));
            cmd.args(args)
                .env_clear()
                .env("HOME", self.0.path())
                .env("USERPROFILE", self.0.path())
                .env("PATH", "/usr/bin:/bin")
                // why: Windows opens no network connection without it
                .env(
                    "SystemRoot",
                    std::env::var_os("SystemRoot").unwrap_or_default(),
                )
                .stdin(Stdio::null());
            cmd
        }

        fn run(&self, args: &[&str]) -> Output {
            self.command(args).output().unwrap()
        }

        fn collect_once(&self) -> Output {
            self.run(&["watch", "--once", "--all-repos"])
        }

        fn watch(&self) -> Child {
            self.command(&["watch", "--all-repos", "--interval-secs", "1"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }

        fn append(&self, session: &str, bytes: &[u8]) {
            let dir = self.0.path().join(".claude/projects/p");
            fs::create_dir_all(&dir).unwrap();
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(format!("{session}.jsonl")))
                .unwrap()
                .write_all(bytes)
                .unwrap();
        }

        fn logs_read(&self) -> i64 {
            let db = self.0.path().join(".local/state/tapekeep/client.db");
            let db = rusqlite::Connection::open(db).unwrap();
            db.query_row("SELECT COUNT(*) FROM source_checkpoints", [], |r| r.get(0))
                .unwrap()
        }

        fn sessions(&self, sessions: usize, lines: usize) -> usize {
            for s in 0..sessions {
                let id = format!("s{s}");
                let log: String = (0..lines).map(|n| line(&id, n, "hello")).collect();
                self.append(&id, log.as_bytes());
            }
            sessions * lines
        }
    }

    fn line(session: &str, n: usize, body: &str) -> String {
        let time = format!("2026-12-20T10:{:02}:{:02}.000Z", n / 60 % 60, n % 60);
        line_at(&time, session, n, body)
    }

    fn line_of_now(session: &str, n: usize, body: &str) -> String {
        line_at(&chrono::Utc::now().to_rfc3339(), session, n, body)
    }

    fn line_at(time: &str, session: &str, n: usize, body: &str) -> String {
        let v = json!({
            "type": "user", "uuid": format!("{session}-{n}"), "sessionId": session,
            "timestamp": time,
            "message": { "role": "user", "content": format!("{n} {body}") },
        });
        format!("{v}\n")
    }

    fn text(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    fn stop(mut child: Child) {
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn two_collectors_and_status_at_once_lose_nothing() {
        let server = Server::start();
        let home = Home::new(&server);
        let lines = home.sessions(80, 5);
        let watchers = [home.watch(), home.watch()];
        let end = Instant::now() + Duration::from_secs(120);
        while server.count() < lines && Instant::now() < end {
            assert!(home.run(&["status"]).status.success());
        }
        watchers.into_iter().for_each(stop);
        assert_eq!(server.count(), lines);
    }

    #[cfg(unix)]
    fn end_politely(child: &mut Child) {
        let pid = child.id().to_string();
        let told = Command::new("kill").args(["-TERM", &pid]).status();
        assert!(told.unwrap().success());
        let ended = child.wait().unwrap();
        assert!(ended.success(), "{ended:?}");
    }

    #[cfg(unix)]
    impl Server {
        fn beats(&self) -> Vec<String> {
            let archive = self.archive.lock().unwrap();
            let status = |(_, told): &(String, serde_json::Value)| told["status"].clone();
            let beats = archive.beats.iter().map(status);
            beats.map(|s| s.as_str().unwrap().to_string()).collect()
        }

        fn wait_for_a_beat(&self) {
            let end = Instant::now() + Duration::from_secs(60);
            while self.beats().is_empty() && Instant::now() < end {
                thread::sleep(Duration::from_millis(20));
            }
            // why: the program learns of the answer a moment after this server has sent it
            thread::sleep(Duration::from_millis(300));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_watcher_says_that_it_records_and_that_it_stopped() {
        let server = Server::start();
        let home = Home::new(&server);
        assert!(home.collect_once().status.success());
        assert!(server.beats().is_empty(), "a single round is no recording");
        let mut watcher = home.watch();
        server.wait_for_a_beat();
        // why: it waits for its turn, so it must not say that it records, nor that it stopped
        let mut second = home
            .command(&["watch", "--all-repos", "--interval-secs", "1"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let said = BufReader::new(second.stderr.take().unwrap());
        let mut said = said.lines().map_while(Result::ok);
        assert!(said.any(|line| line.contains("another Tapekeep is already collecting")));
        end_politely(&mut second);
        assert_eq!(server.beats(), ["active"]);
        end_politely(&mut watcher);
        assert_eq!(server.beats(), ["active", "stopped"]);

        let config = fs::read_to_string(home.0.path().join(".config/tapekeep/config.toml"));
        let config = config.unwrap();
        for (head, told) in &server.archive.lock().unwrap().beats {
            let head = head.to_ascii_lowercase();
            assert!(head.contains("authorization: bearer tk_ing_test\r\n"));
            assert!(head.contains("x-tapekeep-protocol: 1\r\n"));
            assert_eq!(told["collector_version"], env!("CARGO_PKG_VERSION"));
            let client = told["client_id"].as_str().unwrap();
            assert!(config.contains(&format!("\"{client}\"")), "{client}");
            assert_eq!(told.as_object().unwrap().len(), 3, "{told}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_server_without_heartbeats_gets_every_entry_and_no_complaint() {
        let server = Server::start();
        server.archive.lock().unwrap().knows_beats = false;
        let home = Home::new(&server);
        let lines = home.sessions(2, 5);
        let mut watcher = home
            .command(&["watch", "--all-repos", "--interval-secs", "1"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        server.wait_for_a_beat();
        server.wait_for(lines, Duration::from_secs(60));
        end_politely(&mut watcher);
        assert_eq!(server.count(), lines);
        assert_eq!(
            server.beats(),
            ["active"],
            "it has nobody to say goodbye to"
        );
        let mut said = String::new();
        let mut errors = watcher.stderr.take().unwrap();
        errors.read_to_string(&mut said).unwrap();
        for word in ["heartbeat", "404", "no such page"] {
            assert!(!said.contains(word), "{said}");
        }
    }

    #[test]
    fn a_collector_killed_at_any_moment_loses_nothing() {
        let server = Server::start();
        let home = Home::new(&server);
        let lines = home.sessions(80, 5);
        for i in 0..30 {
            let child = home.watch();
            thread::sleep(Duration::from_millis(5 + i * 9));
            stop(child);
        }
        let last = home.watch();
        server.wait_for(lines, Duration::from_secs(120));
        stop(last);
        assert_eq!(server.count(), lines);
    }

    fn made_hours_ago(home: &Home, session: &str, hours: u64, lines: usize, more: &str) {
        let body = format!("{more}{session}");
        let log: String = (0..lines).map(|n| line(session, n, &body)).collect();
        home.append(session, log.as_bytes());
        let path = format!(".claude/projects/p/{session}.jsonl");
        let log = OpenOptions::new()
            .append(true)
            .open(home.0.path().join(path))
            .unwrap();
        log.set_modified(SystemTime::now() - Duration::from_secs(hours * 3600))
            .unwrap();
    }

    #[test]
    fn the_newest_sessions_arrive_first() {
        let server = Server::start();
        let home = Home::new(&server);
        for (session, hours) in [("b", 30), ("d", 1), ("a", 200), ("c", 5)] {
            made_hours_ago(&home, session, hours, 3, "");
        }
        assert!(home.collect_once().status.success());
        assert_eq!(server.count(), 12);
        assert_eq!(server.archive.lock().unwrap().order, ["d", "c", "b", "a"]);
    }

    #[test]
    fn a_long_history_starts_to_arrive_while_it_is_still_being_read() {
        let server = Server::start();
        let home = Home::new(&server);
        let words = "a few ordinary words to read and check ".repeat(200);
        for n in 0..300u64 {
            made_hours_ago(&home, &format!("s{n:03}"), n + 1, 10, &words);
        }
        let mut import = home
            .command(&["watch", "--once", "--all-repos"])
            .spawn()
            .unwrap();
        server.wait_for(1, Duration::from_secs(120));
        let read = home.logs_read();
        assert!((1..300).contains(&read), "{read} logs were read");
        assert!(import.wait().unwrap().success());
        assert_eq!((server.count(), home.logs_read()), (3000, 300));
        assert_eq!(server.archive.lock().unwrap().repeats, 0);
    }

    #[test]
    fn a_single_run_says_when_a_reply_is_still_being_written() {
        let server = Server::start();
        let home = Home::new(&server);
        let chats = home.0.path().join(".gemini/tmp/alpha/chats");
        fs::create_dir_all(&chats).unwrap();
        let one = line("long", 0, "hello");
        let line = |id: &str, kind: &str, more: serde_json::Value| {
            let mut line = json!({ "id": id, "type": kind, "content": id, "timestamp": "2026-12-22T16:14:30.000Z" });
            line.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            format!("{line}\n")
        };
        let start = json!({ "sessionId": "s1", "projectHash": "p", "startTime": "2026-12-22T16:14:29.542Z", "kind": "main" });
        let mut chat = format!("{start}\n{}", line("m1", "user", json!({})));
        let file = chats.join("session-1.jsonl");
        fs::write(&file, format!("{chat}{}", line("m2", "gemini", json!({})))).unwrap();
        // why: this log takes several rounds, and each round looks at the unfinished reply again
        let blank = format!("{}\n", " ".repeat(1 << 20));
        home.append("long", blank.repeat(24).as_bytes());
        home.append("long", one.as_bytes());
        let said = text(&home.collect_once());
        assert!(
            said.contains(" 1 active message still being written"),
            "{said}"
        );
        assert_eq!(server.count(), 2);

        let tokens = json!({ "tokens": { "input": 5, "output": 2, "total": 7 } });
        chat.push_str(&line("m2", "gemini", tokens));
        fs::write(&file, chat).unwrap();
        let said = text(&home.collect_once());
        assert!(!said.contains("being written"), "{said}");
        assert_eq!(server.count(), 3);
    }

    #[test]
    fn a_log_read_in_pieces_saves_the_same_as_one_read() {
        let log: String = (0..60).map(|n| line("s", n, "grüße")).collect();
        let whole = Server::start();
        let home = Home::new(&whole);
        home.append("s", log.as_bytes());
        assert!(home.collect_once().status.success());

        let pieces = Server::start();
        let home = Home::new(&pieces);
        let mut rest = log.as_bytes();
        let mut size = 7usize;
        while !rest.is_empty() {
            let (now, later) = rest.split_at(size.min(rest.len()));
            home.append("s", now);
            assert!(home.collect_once().status.success());
            rest = later;
            size = size * 7 % 1201 + 1;
        }
        assert_eq!(whole.count(), 60);
        assert_eq!(
            whole.archive.lock().unwrap().events,
            pieces.archive.lock().unwrap().events
        );
        assert_eq!(pieces.archive.lock().unwrap().repeats, 0);
    }

    #[test]
    fn a_log_that_grows_while_it_is_read_arrives_whole() {
        let server = Server::start();
        let home = Home::new(&server);
        let watcher = home.watch();
        for n in 0..1500 {
            let line = line("s", n, &"x".repeat(n % 700));
            let (a, b) = line.as_bytes().split_at(line.len() / 2);
            home.append("s", a);
            home.append("s", b);
            thread::sleep(Duration::from_millis(2));
        }
        server.wait_for(1500, Duration::from_secs(120));
        stop(watcher);
        assert_eq!(server.count(), 1500);
    }

    #[test]
    fn a_session_of_80_mb_arrives_whole() {
        let server = Server::start();
        let home = Home::new(&server);
        let body = "all work and no play ".repeat(380);
        let lines = (80 << 20) / body.len();
        let log: String = (0..lines).map(|n| line("big", n, &body)).collect();
        home.append("big", log.as_bytes());
        drop(log);
        let out = home.collect_once();
        assert_eq!(server.count(), lines, "{}", text(&out));
    }

    #[test]
    fn a_smaller_server_limit_loses_nothing() {
        let server = Server::start();
        server.archive.lock().unwrap().max_unpacked = 200_000;
        let home = Home::new(&server);
        for n in 0..400 {
            home.append("s", line("s", n, &"y".repeat(1500)).as_bytes());
        }
        let out = home.collect_once();
        assert_eq!(server.count(), 400, "{}", text(&out));
    }

    #[test]
    fn one_refused_line_does_not_cost_the_session_and_status_says_so() {
        let server = Server::start();
        server.archive.lock().unwrap().refuse_text = Some("POISON");
        let home = Home::new(&server);
        for n in 0..50 {
            let body = if n == 20 { "POISON" } else { "fine" };
            home.append("s", line("s", n, body).as_bytes());
        }
        home.collect_once();
        assert_eq!(server.count(), 49);
        for command in ["status", "doctor"] {
            let said = text(&home.run(&[command]));
            assert!(said.contains("looks_like_a_secret"), "{command}: {said}");
            assert!(said.contains("s.jsonl"), "{command}: {said}");
        }
    }

    #[test]
    fn a_rejected_token_stops_uploads_only_until_it_works_again() {
        let server = Server::start();
        server.archive.lock().unwrap().token_ok = false;
        let home = Home::new(&server);
        let lines = home.sessions(5, 5);
        let watcher = home.watch();
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(server.count(), 0);
        server.archive.lock().unwrap().token_ok = true;
        server.wait_for(lines, Duration::from_secs(120));
        stop(watcher);
        assert_eq!(server.count(), lines);
    }

    #[test]
    fn sessions_waiting_for_one_server_never_go_to_another() {
        let (old, new) = (Server::start(), Server::start());
        old.archive.lock().unwrap().token_ok = false;
        let home = Home::new(&old);
        let lines = home.sessions(3, 5);
        home.collect_once();

        let login = |s: &Server| home.run(&["--url", &s.url, "--token", "tk_ing_test", "login"]);
        assert!(login(&new).status.success());
        home.append(
            "s0",
            line_of_now("s0", 100, "for the new server").as_bytes(),
        );
        home.collect_once();
        assert_eq!((old.count(), new.count()), (0, 1));
        let said = text(&home.run(&["status"]));
        assert!(
            said.contains(&format!("15 entries kept for {}", old.url)),
            "{said}"
        );

        old.archive.lock().unwrap().token_ok = true;
        assert!(login(&old).status.success());
        home.collect_once();
        assert_eq!((old.count(), new.count()), (lines, 1));
    }

    #[test]
    fn an_old_queue_is_finished_before_anything_goes_to_another_server() {
        let (old, new) = (Server::start(), Server::start());
        let home = Home::new(&old);
        home.sessions(1, 2);
        let state = home.0.path().join(".local/state/tapekeep");
        fs::create_dir_all(&state).unwrap();
        rusqlite::Connection::open(state.join("client.db"))
            .unwrap()
            .execute_batch("CREATE TABLE spool_queue (chunk_id TEXT, event_count INTEGER);")
            .unwrap();
        let config = home.0.path().join(".config/tapekeep/config.toml");
        let before = fs::read_to_string(&config).unwrap();
        let to_new = ["--url", new.url.as_str(), "--token", "tk_ing_test"];
        for command in [
            &["watch", "--once", "--all-repos"][..],
            &["login"],
            &["connect", "--no-service", "--all-repos"],
            &["init"],
            &["up", "--once", "--port", "1", "--leave-team"],
        ] {
            let is_up = command[0] == "up";
            let args: Vec<_> = to_new
                .iter()
                .filter(|_| !is_up)
                .chain(command)
                .copied()
                .collect();
            let out = home.run(&args);
            assert!(!out.status.success(), "{command:?}");
            assert!(
                text(&out).contains("still waiting for"),
                "{command:?}: {}",
                text(&out)
            );
        }
        assert_eq!(new.count(), 0);
        assert_eq!(fs::read_to_string(&config).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn the_local_archive_keeps_its_uploads_on_a_new_port_and_gets_no_others() {
        use std::os::unix::fs::PermissionsExt;

        let (first_port, tunnel, second_port) = (Server::start(), Server::start(), Server::start());
        for server in [&first_port, &tunnel] {
            server.archive.lock().unwrap().token_ok = false;
        }
        let home = Home(tempfile::tempdir().unwrap());
        let daemon = home.0.path().join("tapekeepd");
        fs::write(&daemon, include_str!("fake_tapekeepd.py")).unwrap();
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
        let up = |server: &Server| {
            let (port, _held) = super::ports::reserve();
            let port = port.to_string();
            let backend = server.url.rsplit(':').next().unwrap();
            fs::write(home.0.path().join(format!("backend-{port}")), backend).unwrap();
            let daemon = daemon.to_str().unwrap();
            let args = [
                "up",
                "--once",
                "--leave-team",
                "--port",
                &port,
                "--tapekeepd",
            ];
            let out = home.run(&[&args[..], &[daemon]].concat());
            assert!(out.status.success(), "{}", text(&out));
        };
        let _stop = StopServers(home.0.path().to_path_buf());
        let login = || home.run(&["--url", &tunnel.url, "--token", "tk_ing_team", "login"]);

        let for_local = home.sessions(2, 3);
        up(&first_port);
        assert!(login().status.success());
        home.append("s0", line_of_now("s0", 100, "for the team").as_bytes());
        home.collect_once();
        up(&second_port);
        assert_eq!((second_port.count(), tunnel.count()), (for_local, 0));
        let config = fs::read_to_string(home.0.path().join(".config/tapekeep/config.toml"));
        assert!(!config.unwrap().contains("tk_ing_team"));

        tunnel.archive.lock().unwrap().token_ok = true;
        assert!(login().status.success());
        home.collect_once();
        assert_eq!((second_port.count(), tunnel.count()), (for_local, 1));
    }

    fn import(home: &Home, words: std::ops::Range<usize>) -> Child {
        let lines: String = words
            .map(|n| json!({"session_id": "imp", "timestamp": 1_797_768_000 + n, "role": "user", "content": format!("word {n}")}))
            .map(|v| format!("{v}\n"))
            .collect();
        let mut child = home
            .command(&["ingest", "--all-repos", "--flush"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(lines.as_bytes()).unwrap();
        child
    }

    #[test]
    fn imports_at_the_same_moment_beside_a_watcher_give_every_message_its_own_number() {
        let server = Server::start();
        let home = Home::new(&server);
        let lines = home.sessions(3, 5);
        let watcher = home.watch();
        server.wait_for(lines, Duration::from_secs(120));
        let imports: Vec<_> = (0..6).map(|n| import(&home, n * 20..n * 20 + 20)).collect();
        for child in imports {
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{}", text(&out));
            assert!(
                text(&out).contains("Flushed via the running Tapekeep watcher.")
                    || text(&out).contains("watcher uploads them"),
                "{}",
                text(&out)
            );
        }
        server.wait_for(lines + 120, Duration::from_secs(120));
        stop(watcher);
        let archive = server.archive.lock().unwrap();
        let imported = archive.events.values().filter(|e| e.1.starts_with("word"));
        let mut numbers: Vec<_> = imported.map(|e| e.0).collect();
        numbers.sort_unstable();
        assert_eq!(numbers, (1..=120).collect::<Vec<i64>>());
        drop(archive);

        let status = home.run(&["status"]);
        let status = text(&status);
        assert!(status.contains("Logs Read        : 3"), "{status}");
    }

    // why: the system may pick a port that some other program already uses on the second address
    fn taken_on_one_address(taken: &str, free: &str) -> Option<TcpListener> {
        let has_both = TcpListener::bind(format!("{free}:0")).is_ok();
        for _ in 0..100 {
            let ours = TcpListener::bind(format!("{taken}:0")).ok()?;
            let port = ours.local_addr().unwrap().port();
            if !has_both || TcpListener::bind(format!("{free}:{port}")).is_ok() {
                return Some(ours);
            }
        }
        panic!("no port is free on {free}");
    }

    #[test]
    fn a_telemetry_port_that_is_taken_on_either_address_stops_the_start_and_is_named() {
        let server = Server::start();
        for (taken, free) in [("127.0.0.1", "[::1]"), ("[::1]", "127.0.0.1")] {
            let Some(other) = taken_on_one_address(taken, free) else {
                continue;
            };
            let addr = other.local_addr().unwrap();
            let listen = format!("127.0.0.1:{}", addr.port());
            let home = Home::new(&server);
            let out = home.run(&["watch", "--all-repos", "--otlp-listen", &listen]);
            assert!(!out.status.success(), "{}", text(&out));
            let wanted = format!("another program is already listening on {addr}");
            assert!(text(&out).contains(&wanted), "{}", text(&out));
            assert!(!text(&out).contains("doctor"), "{}", text(&out));
        }
    }

    #[test]
    fn telemetry_is_refused_by_a_command_that_ends_at_once() {
        let server = Server::start();
        let home = Home::new(&server);
        let out = home.run(&["watch", "--once", "--otlp-listen", "127.0.0.1:0"]);
        assert!(!out.status.success(), "{}", text(&out));
        assert!(text(&out).contains("keeps running"), "{}", text(&out));
    }

    fn hold_the_lock(home: &Home) -> Collector {
        let state = home.0.path().join(".local/state/tapekeep");
        let end = Instant::now() + Duration::from_secs(60);
        while Instant::now() < end {
            if let Some(held) = Collector::open(&state, Limits::default()).unwrap() {
                return held;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("the collector lock stayed taken");
    }

    #[test]
    fn a_collector_that_is_just_stopping_is_waited_for_and_a_running_one_is_named() {
        let server = Server::start();
        let home = Home::new(&server);
        let lines = home.sessions(1, 3);

        let stopping = hold_the_lock(&home);
        let once = home
            .command(&["watch", "--once", "--all-repos"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(400));
        drop(stopping);
        let out = once.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(server.count(), lines);

        let _running = hold_the_lock(&home);
        let out = home.collect_once();
        assert!(!out.status.success());
        assert!(text(&out).contains("already collecting"), "{}", text(&out));
    }
}
