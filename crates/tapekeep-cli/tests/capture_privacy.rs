#[cfg(test)]
mod capture_privacy {
    use std::collections::BTreeSet;
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tapekeep_schema::{BatchEnvelope, Visibility, zstd_decompress_bounded};
    use tapekeep_spool::{Answer, Collector, Limits};
    use tempfile::TempDir;

    struct Home(TempDir);

    impl Home {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn repo(&self, name: &str) -> PathBuf {
            let dir = self.0.path().join("src").join(name);
            fs::create_dir_all(dir.join(".git")).unwrap();
            let config = format!("[remote \"origin\"]\n\turl = git@github.com:acme/{name}.git\n");
            fs::write(dir.join(".git/config"), config).unwrap();
            dir
        }

        fn run(&self, args: &[&str]) -> String {
            let out = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
                .args(args)
                .env_clear()
                .env("HOME", self.0.path())
                .env("USERPROFILE", self.0.path())
                .env("APPDATA", self.0.path())
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        }

        fn spooled(&self) -> Vec<BatchEnvelope> {
            let state = self.0.path().join(".local/state/tapekeep");
            // why: a program another test is just starting shares our open lock until it runs
            let end = Instant::now() + Duration::from_secs(60);
            let mut queue = loop {
                match Collector::open(&state, Limits::default()).unwrap() {
                    Some(queue) => break queue,
                    None if Instant::now() < end => thread::sleep(Duration::from_millis(5)),
                    None => panic!("the collector lock stayed taken"),
                }
            };
            queue.resume().unwrap();
            let mut batches = Vec::new();
            while let Some(upload) = queue.next_upload("", 0).unwrap() {
                let raw = zstd_decompress_bounded(&upload.payload, 64 << 20, 10_000).unwrap();
                batches.push(serde_json::from_slice(&raw).unwrap());
                let later = Answer::TryLater {
                    reason: String::new(),
                    after: None,
                };
                queue.settle(&upload, later, 0).unwrap();
            }
            batches
        }

        #[cfg(unix)]
        fn forget_uploads(&self) {
            let db = self.0.path().join(".local/state/tapekeep/client.db");
            let conn = rusqlite::Connection::open(db).unwrap();
            conn.execute("DELETE FROM uploads", []).unwrap();
        }

        fn saved_events(&self) -> BTreeSet<String> {
            let batches = self.spooled();
            let events = batches.iter().flat_map(|b| &b.events);
            events.map(|e| e.event_uid.clone()).collect()
        }

        fn captured(&self, marker: &str) -> bool {
            self.spooled()
                .iter()
                .any(|b| serde_json::to_string(b).unwrap().contains(marker))
        }

        fn claude_line(&self, session: &str, cwd: Option<&Path>, content: &Value) {
            let dir = self.0.path().join(".claude/projects/p");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{session}.jsonl"));
            let n = fs::read_to_string(&path)
                .unwrap_or_default()
                .lines()
                .count();
            let mut line = json!({
                "type": "user", "uuid": format!("{session}-{n}"), "sessionId": session,
                "timestamp": "2026-12-20T10:00:00.000Z",
                "message": { "role": "user", "content": content },
            });
            if let Some(cwd) = cwd {
                line["cwd"] = json!(cwd);
            }
            append(&path, &line);
        }

        fn goose_dir(&self) -> PathBuf {
            self.0.path().join(if cfg!(windows) {
                "Block/goose/data/sessions"
            } else {
                ".local/share/goose/sessions"
            })
        }

        fn goose_db(&self, sessions: &[(&str, &Path, usize)]) {
            fs::create_dir_all(self.goose_dir()).unwrap();
            let mut conn =
                rusqlite::Connection::open(self.goose_dir().join("sessions.db")).unwrap();
            conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, description TEXT, working_dir TEXT);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content_json TEXT, created_timestamp INTEGER);",
        )
        .unwrap();
            let tx = conn.transaction().unwrap();
            for (id, cwd, messages) in sessions {
                tx.execute(
                    "INSERT INTO sessions VALUES (?1, ?1, ?2)",
                    [*id, &cwd.to_string_lossy()],
                )
                .unwrap();
                for n in 0..*messages {
                    let content = json!([{ "type": "text", "text": format!("MARK-{id}-{n}.") }]);
                    tx.execute(
                    "INSERT INTO messages(session_id, role, content_json, created_timestamp) VALUES (?1, 'user', ?2, 1766311200)",
                    [*id, &content.to_string()],
                )
                .unwrap();
                }
            }
            tx.commit().unwrap();
        }

        fn goose_message(&self, id: &str, text: &str) {
            let conn = rusqlite::Connection::open(self.goose_dir().join("sessions.db")).unwrap();
            let content = json!([{ "type": "text", "text": text }]).to_string();
            let sql = "INSERT INTO messages(session_id, role, content_json, created_timestamp) VALUES (?1, 'user', ?2, 1766311300)";
            conn.execute(sql, [id, &content]).unwrap();
        }
    }

    fn append(path: &Path, line: &Value) {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(f, "{line}").unwrap();
    }

    #[test]
    fn a_repo_with_a_traceignore_is_not_captured() {
        let home = Home::new();
        let nda = home.repo("nda");
        fs::write(nda.join(".traceignore"), "*\n").unwrap();
        home.claude_line("ignored", Some(&nda), &json!("MARK-NDA"));
        home.claude_line("control", Some(&home.repo("open")), &json!("MARK-OPEN"));
        home.run(&["init", "--all-repos"]);
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-OPEN"));
        assert!(!home.captured("MARK-NDA"));

        home.claude_line("ignored", None, &json!("MARK-LATER"));
        home.run(&["watch", "--once"]);
        assert!(!home.captured("MARK-LATER"));
    }

    #[test]
    fn chats_that_a_rule_leaves_out_are_counted_and_come_back_with_it() {
        let home = Home::new();
        let (nda, open) = (home.repo("work/nda"), home.repo("open"));
        let rules = home.0.path().join("src").join("work").join(".traceignore");
        let own = open.join(".traceignore");
        let status = || {
            let json: Value = serde_json::from_str(&home.run(&["status", "--json"])).unwrap();
            let left_out = json["left_out_by_traceignore"].as_array().unwrap().iter();
            let left_out = left_out.map(|f| (f["file"].clone(), f["chats"].as_u64().unwrap()));
            let errors = json["last_poll_errors"].as_array().unwrap().iter();
            let errors: Vec<_> = errors.map(|e| e["path"].clone()).collect();
            (left_out.collect::<Vec<_>>(), errors)
        };
        fs::write(&rules, "nda\n").unwrap();
        fs::write(&own, "sub\n").unwrap();
        home.claude_line("ignored", Some(&nda), &json!("MARK-NDA"));
        home.claude_line("sub", Some(&open.join("sub")), &json!("MARK-SUB"));
        home.claude_line("control", Some(&open), &json!("MARK-OPEN"));
        home.goose_db(&[("g1", &nda, 3), ("g2", &open, 700), ("g3", &nda, 2)]);
        home.run(&["init", "--all-repos"]);
        for _ in 0..2 {
            home.run(&["watch", "--once"]);
            assert_eq!(home.saved_events().len(), 701);
            let left_out = vec![(json!(rules), 3), (json!(own), 1)];
            assert_eq!(status(), (left_out, Vec::new()));
        }
        let text = home.run(&["status"]);
        for part in [
            format!("3 chats by {}", rules.display()),
            "1 chat by ".to_string(),
        ] {
            assert!(text.contains(&part), "{text}");
        }
        assert!(!text.contains("NOT complete"), "{text}");

        fs::write(&rules, "[nda\n").unwrap();
        home.goose_message("g2", "MARK-LATER");
        home.goose_message("g3", "MARK-NDA-LATER");
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 702);
        let left_out = vec![(json!(rules), 3), (json!(own), 1)];
        assert_eq!(status(), (left_out, vec![json!(rules)]));

        fs::write(&rules, "other\n").unwrap();
        for _ in 0..2 {
            home.run(&["watch", "--once"]);
            assert_eq!(home.saved_events().len(), 709);
            assert_eq!(status(), (vec![(json!(own), 1)], Vec::new()));
        }
        fs::remove_file(&own).unwrap();
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 710);
        assert_eq!(status(), (Vec::new(), Vec::new()));
        assert!(!home.run(&["status"]).contains("Left Out"));
    }

    #[test]
    fn a_chat_that_goes_on_in_a_left_out_folder_arrives_whole_when_the_rule_goes() {
        let home = Home::new();
        let nda = home.repo("nda");
        home.run(&["init", "--all-repos"]);
        home.claude_line("s", Some(&home.repo("open")), &json!("MARK-1"));
        home.goose_db(&[("g", &nda, 2)]);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 3);
        fs::write(nda.join(".traceignore"), "*\n").unwrap();
        for text in ["MARK-2", "MARK-3"] {
            home.claude_line("s", Some(&nda), &json!(text));
            home.goose_message("g", text);
            home.run(&["watch", "--once"]);
            assert_eq!(home.saved_events().len(), 3);
            assert!(home.run(&["status"]).contains("2 chats by "));
        }
        fs::remove_file(nda.join(".traceignore")).unwrap();
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 7);
        assert!(!home.run(&["status"]).contains("Left Out"));
    }

    #[test]
    fn an_allowlist_holds_back_other_repos_in_the_same_database() {
        let home = Home::new();
        let (allowed, private) = (home.repo("allowed"), home.repo("private"));
        home.goose_db(&[("ok", &allowed, 1), ("secret", &private, 1)]);
        home.run(&["init", "--allow-repo", "github.com/acme/allowed"]);
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-ok-0."));
        assert!(!home.captured("MARK-secret-"));
        assert!(home.spooled().iter().all(|b| b.sessions.len() == 1));
    }

    #[test]
    fn an_allowlist_reads_past_other_repos_and_catches_up_when_it_grows() {
        let home = Home::new();
        let (allowed, private) = (home.repo("allowed"), home.repo("private"));
        home.goose_db(&[("secret", &private, 130), ("ok", &allowed, 1)]);
        home.run(&["init", "--allow-repo", "github.com/acme/allowed"]);
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-ok-0."));
        assert!(!home.captured("MARK-secret-"));

        home.run(&[
            "init",
            "--allow-repo",
            "github.com/acme/allowed",
            "--allow-repo",
            "github.com/acme/private",
        ]);
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-secret-0."));
    }

    #[cfg(unix)]
    #[test]
    fn a_list_set_later_sends_nothing_that_was_read_before() {
        let home = Home::new();
        let (allowed, private) = (home.repo("allowed"), home.repo("private"));
        let list = ["init", "--allow-repo", "github.com/acme/allowed"];
        home.goose_db(&[("ok", &allowed, 3), ("secret", &private, 1)]);
        home.run(&["init", "--all-repos"]);
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-ok-0."));
        home.forget_uploads();

        home.run(&list);
        home.run(&["watch", "--once"]);
        assert!(!home.captured("MARK-"));
        home.goose_message("ok", "MARK-NEW");
        home.goose_message("secret", "MARK-secret-new");
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-NEW") && !home.captured("MARK-ok-"));
        assert!(!home.captured("MARK-secret-"));

        home.run(&["init", "--all-repos"]);
        home.goose_message("ok", "MARK-ALONE");
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-ALONE") && home.captured("MARK-secret-new"));
        home.forget_uploads();
        home.run(&list);
        home.run(&["watch", "--once"]);
        assert!(!home.captured("MARK-"));
    }

    #[cfg(unix)]
    #[test]
    fn nothing_from_before_the_border_is_sent_whatever_is_read_again() {
        let home = Home::new();
        let repo = home.repo("shop");
        let line = |n: usize, at: &str, more: &Value| {
            let mut line = json!({
                "type": "user", "uuid": format!("u{n}"), "sessionId": "open", "cwd": repo,
                "timestamp": at, "message": { "role": "user", "content": format!("MARK-{n}.") },
            });
            line.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            append(&home.0.path().join(".claude/projects/p/open.jsonl"), &line);
        };
        fs::create_dir_all(home.0.path().join(".claude/projects/p")).unwrap();
        let (old, new) = ("2026-12-20T10:00:00.000Z", "2026-12-20T12:00:00.000Z");
        line(0, old, &json!({}));
        home.goose_db(&[("old", &repo, 1)]);
        home.run(&["init", "--all-repos"]);
        let config = home.0.path().join(".config/tapekeep/config.toml");
        let border = "send_from = \"2025-12-21T10:00:30Z\"\n";
        let no_border = fs::read_to_string(&config).unwrap();
        fs::write(&config, format!("{border}{no_border}")).unwrap();
        home.run(&["watch", "--once"]);
        // why: Goose dates its messages 2025-12-21 10:00:00, and Claude Code's line is newer than that border
        assert!(home.captured("MARK-0.") && !home.captured("MARK-old-"));

        let border = "send_from = \"2026-12-20T11:00:00Z\"\n";
        fs::write(&config, format!("{border}{no_border}")).unwrap();
        home.forget_uploads();
        line(1, new, &json!({}));
        home.goose_message("old", "MARK-goose-still-old");
        let state = home.0.path().join(".local/state/tapekeep");
        for lost in [&[][..], &["client.db"]] {
            for file in lost {
                let _ = fs::remove_file(state.join(file));
            }
            home.run(&["watch", "--once"]);
            assert!(home.captured("MARK-1."));
            assert!(!home.captured("MARK-0.") && !home.captured("MARK-goose"));
        }
        for batch in home.spooled() {
            for chat in &batch.sessions {
                assert_eq!(chat.started_at.to_rfc3339(), "2026-12-20T12:00:00+00:00");
                assert_eq!(chat.title.as_deref(), Some("MARK-1."));
            }
        }

        fs::write(&config, &no_border).unwrap();
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-0.") && home.captured("MARK-goose"));
    }

    #[test]
    fn an_allowlist_keeps_later_lines_that_do_not_name_their_folder() {
        let home = Home::new();
        home.claude_line("s", Some(&home.repo("allowed")), &json!("MARK-FIRST"));
        home.run(&["init", "--allow-repo", "github.com/acme/allowed"]);
        home.run(&["watch", "--once"]);
        home.claude_line("s", None, &json!("MARK-SECOND"));
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-FIRST") && home.captured("MARK-SECOND"));
    }

    #[test]
    fn an_allowlist_saves_nothing_after_a_session_moves_to_another_repo() {
        let home = Home::new();
        let (allowed, private) = (home.repo("allowed"), home.repo("private"));
        home.claude_line("s", Some(&allowed), &json!("MARK-BEFORE"));
        home.claude_line("s", Some(&private), &json!("MARK-PRIVATE"));
        home.claude_line("s", Some(&allowed), &json!("MARK-BACK"));
        home.run(&["init", "--allow-repo", "github.com/acme/allowed"]);
        for _ in 0..3 {
            home.run(&["watch", "--once"]);
        }
        assert!(home.captured("MARK-BEFORE"));
        assert!(!home.captured("MARK-PRIVATE") && !home.captured("MARK-BACK"));

        home.claude_line("other", Some(&private), &json!("never in an allowed repo"));
        home.run(&["watch", "--once"]);
        let status = home.run(&["status"]);
        assert!(status.contains("1 session is saved only up to where github.com/acme/private"));
        let (_, command) = status.split_once("to save the rest: tapekeep ").unwrap();
        let command: Vec<_> = command.lines().next().unwrap().split(' ').collect();
        assert_eq!(command.len(), 5);
        home.run(&command);
        assert!(!home.run(&["status"]).contains("saved only up to"));
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-PRIVATE") && home.captured("MARK-BACK"));
        assert!(home.captured("MARK-BEFORE"));
        assert!(!home.run(&["status"]).contains("saved only up to"));
    }

    #[test]
    fn an_allowlist_saves_only_the_allowed_parts_of_a_session_started_above_its_repos() {
        let home = Home::new();
        let allowed = home.repo("allowed");
        let above = home.0.path().join("src");
        home.claude_line("s", Some(&above), &json!("MARK-ABOVE"));
        home.claude_line("s", Some(&allowed), &json!("MARK-INSIDE"));
        home.claude_line("s", Some(&above), &json!("MARK-OUT-AGAIN"));
        home.claude_line("s", Some(&allowed), &json!("MARK-IN-AGAIN"));
        home.run(&["init", "--allow-repo", "github.com/acme/allowed"]);
        home.run(&["watch", "--once"]);
        assert!(home.captured("MARK-INSIDE") && home.captured("MARK-IN-AGAIN"));
        assert!(!home.captured("MARK-ABOVE") && !home.captured("MARK-OUT-AGAIN"));
    }

    #[test]
    fn a_chat_outside_any_repo_arrives_whole_when_everything_is_allowed_later() {
        for (name, first) in [
            ("one repo", Some("github.com/acme/allowed")),
            ("nothing", None),
        ] {
            let home = Home::new();
            for n in 0..90 {
                let text = format!("MARK-{n}. {}", "word ".repeat(10_000));
                home.claude_line("long", Some(home.0.path()), &json!(text));
            }
            home.claude_line("short", Some(home.0.path()), &json!("MARK-SHORT"));
            if let Some(repo) = first {
                home.run(&["init", "--allow-repo", repo]);
            }
            home.run(&["watch", "--once"]);
            home.run(&["watch", "--once"]);
            assert!(!home.captured("MARK-"), "{name}");

            home.run(&["init", "--all-repos"]);
            home.run(&["watch", "--once"]);
            assert_eq!(home.saved_events().len(), 91, "{name}");
            assert!(home.run(&["status"]).contains("Logs Read        : 2"));
        }
    }

    #[test]
    fn the_part_outside_the_list_arrives_later_and_makes_the_session_private() {
        let home = Home::new();
        let (allowed, other) = (home.repo("allowed"), home.repo("other"));
        let above = home.0.path().join("src");
        home.claude_line("s", Some(&above), &json!("MARK-ABOVE"));
        home.claude_line("s", Some(&allowed), &json!("MARK-INSIDE"));
        home.claude_line("s", Some(&above), &json!("MARK-OUT-AGAIN"));
        home.claude_line("t", Some(&above), &json!("MARK-ABOVE-T"));
        home.claude_line("t", Some(&other), &json!("MARK-OTHER"));
        home.run(&["init", "--allow-repo", "github.com/acme/allowed"]);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 1);
        assert!(home.captured("MARK-INSIDE"));

        home.run(&["init", "--allow-repo", "github.com/acme/other"]);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 2);
        assert!(home.captured("MARK-OTHER") && !home.captured("MARK-ABOVE"));
        let batches = home.spooled();
        assert!(batches.iter().all(|b| b.sessions[0].visibility.is_none()));

        home.run(&["init", "--all-repos"]);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 5);
        let batches = home.spooled();
        let is_above = |b: &&BatchEnvelope| b.events[0].text_body.contains("MARK-ABOVE");
        let above: Vec<_> = batches.iter().filter(is_above).collect();
        assert_eq!(above.len(), 2);
        for batch in above {
            assert_eq!(batch.sessions[0].visibility, Some(Visibility::Private));
        }
    }

    #[test]
    fn status_says_that_a_chat_in_a_file_over_the_limit_is_not_saved() {
        let home = Home::new();
        let repo = home.repo("r");
        home.claude_line("s", Some(&repo), &json!("MARK-SMALL"));
        home.run(&["init", "--all-repos"]);
        home.run(&["watch", "--once"]);
        let status = home.run(&["status"]);
        assert!(!status.contains("NOT") && !status.contains("everything else"));

        let chats = home.0.path().join(".copilot/w/chatSessions");
        fs::create_dir_all(&chats).unwrap();
        let big = fs::File::create(chats.join("big.json")).unwrap();
        big.set_len((512 << 20) + 1).unwrap();
        home.run(&["watch", "--once"]);
        let status = home.run(&["status"]);
        assert!(status.contains("NOT complete: 1 file could not be read"));
        assert!(!status.contains("everything read so far"));
        let line = status.lines().find(|l| l.contains("big.json")).unwrap();
        assert!(line.contains("NOT saved: this chat's file has 513 MB"));
        assert!(line.contains("Tapekeep reads at most 512 MB"));
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn is_root(home: &Home) -> bool {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(home.0.path()).unwrap().uid() == 0
    }

    #[cfg(unix)]
    #[test]
    fn a_chat_in_a_closed_folder_is_named_and_arrives_when_the_folder_opens() {
        let home = Home::new();
        if is_root(&home) {
            return;
        }
        let (open, closed) = (home.repo("open"), home.repo("closed"));
        let plain = home.0.path().join("no repo");
        fs::create_dir_all(plain.join("deep")).unwrap();
        home.claude_line("a", Some(&open), &json!("MARK-OPEN"));
        home.claude_line("b", Some(&closed), &json!("MARK-B"));
        home.claude_line("c", Some(&closed.join("src")), &json!("MARK-C"));
        home.claude_line("d", Some(&plain.join("deep")), &json!("MARK-D"));
        home.goose_db(&[("g1", &closed, 3), ("g2", &open, 700), ("g3", &closed, 2)]);
        home.run(&["init", "--all-repos"]);
        set_mode(&closed, 0o000);
        set_mode(&plain, 0o000);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 701);

        for _ in 0..2 {
            home.run(&["watch", "--once"]);
            for command in ["status", "doctor"] {
                let said = home.run(&[command]);
                let line = |what: &str| said.lines().any(|l| l.contains(what));
                assert!(line("NOT complete: 4 chats are not saved"), "{said}");
                assert!(
                    line(&format!("may not open {}", closed.display())),
                    "{said}"
                );
                assert!(
                    line(&format!("chmod u+rx '{}'", closed.display())),
                    "{said}"
                );
                assert!(line("1 chat is not saved"), "{said}");
                assert!(line(&format!("may not open {}", plain.display())), "{said}");
            }
        }
        let json: Value = serde_json::from_str(&home.run(&["--json", "status"])).unwrap();
        assert_eq!(json["closed_folders"][0]["chats"], 4);
        assert_eq!(json["closed_folders"][0]["folder"], json!(closed));

        set_mode(&plain, 0o755);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 702);
        set_mode(&closed, 0o755);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 709);
        assert!(!home.run(&["status"]).contains("NOT complete"));
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 709);
    }

    #[cfg(unix)]
    #[test]
    fn a_chat_that_goes_on_in_a_closed_folder_arrives_whole_later() {
        let home = Home::new();
        if is_root(&home) {
            return;
        }
        let closed = home.0.path().join("closed");
        fs::create_dir_all(&closed).unwrap();
        home.run(&["init", "--all-repos"]);
        home.claude_line("s", Some(home.0.path()), &json!("MARK-1"));
        home.run(&["watch", "--once"]);
        set_mode(&closed, 0o000);
        for (cwd, text) in [(&closed, "MARK-2"), (&closed, "MARK-3")] {
            home.claude_line("s", Some(cwd), &json!(text));
            home.run(&["watch", "--once"]);
            assert_eq!(home.saved_events().len(), 1);
            assert!(home.run(&["status"]).contains("1 chat is not saved"));
        }
        set_mode(&closed, 0o755);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 3);
        assert!(!home.run(&["status"]).contains("NOT complete"));
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_chat_is_not_named_when_its_folder_closes_and_another_one_opens() {
        let home = Home::new();
        if is_root(&home) {
            return;
        }
        let [a, b, c] = ["a", "b", "c"].map(|name| home.repo(name));
        let chats = |json: &str| -> u64 {
            let status: Value = serde_json::from_str(json).unwrap();
            let folders = status["closed_folders"].as_array().unwrap();
            folders.iter().map(|f| f["chats"].as_u64().unwrap()).sum()
        };
        home.goose_db(&[("b1", &b, 2), ("a1", &a, 700), ("a2", &a, 3), ("c1", &c, 1)]);
        home.run(&["init", "--all-repos"]);
        set_mode(&b, 0o000);
        set_mode(&c, 0o000);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 703);
        assert_eq!(chats(&home.run(&["--json", "status"])), 2);

        set_mode(&a, 0o000);
        home.goose_message("a2", "MARK-NEW-1");
        set_mode(&b, 0o755);
        home.run(&["watch", "--once"]);
        for _ in 0..2 {
            assert_eq!(home.saved_events().len(), 705);
            let status = home.run(&["status"]);
            let line = |what: &str| status.lines().any(|l| l.contains(what));
            assert!(line(&format!("may not open {},", a.display())), "{status}");
            assert!(line(&format!("may not open {},", c.display())), "{status}");
            assert_eq!(chats(&home.run(&["--json", "status"])), 2);
            home.run(&["watch", "--once"]);
        }
        home.goose_message("a1", "MARK-NEW-2");
        home.run(&["watch", "--once"]);
        assert_eq!(chats(&home.run(&["--json", "status"])), 3);
        set_mode(&a, 0o755);
        set_mode(&c, 0o755);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 708);
        assert!(!home.run(&["status"]).contains("NOT complete"));
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_folder_that_a_rule_above_it_leaves_out_is_not_named() {
        let home = Home::new();
        if is_root(&home) {
            return;
        }
        let above = home.0.path().join("w");
        let closed = above.join("b");
        fs::create_dir_all(&closed).unwrap();
        fs::write(above.join(".traceignore"), "b/\n").unwrap();
        home.claude_line("s", Some(&closed), &json!("MARK-1"));
        home.run(&["init", "--all-repos"]);
        set_mode(&closed, 0o000);
        home.run(&["watch", "--once"]);
        assert!(home.saved_events().is_empty());
        assert!(!home.run(&["status"]).contains("NOT complete"));

        fs::write(above.join(".traceignore"), "other/\n").unwrap();
        home.run(&["watch", "--once"]);
        assert!(home.run(&["status"]).contains("1 chat is not saved"));
        set_mode(&closed, 0o755);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn status_names_the_reason_that_counts_now() {
        let home = Home::new();
        if is_root(&home) {
            return;
        }
        let nda = home.repo("nda");
        let above = nda.parent().unwrap().join(".traceignore");
        let own = nda.join(".traceignore");
        home.claude_line("c", Some(&nda), &json!("MARK-1"));
        home.goose_db(&[("g", &nda, 2)]);
        home.run(&["init", "--all-repos"]);
        let look = || {
            home.run(&["watch", "--once"]);
            assert!(home.saved_events().is_empty());
            home.run(&["status"])
        };
        let is_named =
            |said: &str, file: &Path| said.contains(&format!("2 chats by {}\n", file.display()));
        fs::write(&above, "nda\n").unwrap();
        for _ in 0..2 {
            let said = look();
            assert!(is_named(&said, &above), "{said}");
        }
        fs::write(&own, "*\n").unwrap();
        fs::remove_file(&above).unwrap();
        let said = look();
        assert!(is_named(&said, &own), "{said}");
        assert!(!said.contains(&format!("{}\n", above.display())), "{said}");

        set_mode(&nda, 0o000);
        for _ in 0..2 {
            let said = look();
            assert!(said.contains("2 chats are not saved"), "{said}");
            assert!(!said.contains("Left Out"), "{said}");
        }
        fs::write(&above, "nda\n").unwrap();
        let said = look();
        assert!(is_named(&said, &above), "{said}");
        assert!(!said.contains("NOT complete"), "{said}");

        fs::remove_file(&above).unwrap();
        assert!(look().contains("2 chats are not saved"));
        set_mode(&nda, 0o755);
        fs::remove_file(&own).unwrap();
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 3);
        assert!(!home.run(&["status"]).contains("Left Out"));
    }

    #[cfg(unix)]
    #[test]
    fn a_rule_that_leaves_a_chat_out_is_no_news_but_an_unreadable_rule_file_is() {
        let home = Home::new();
        if is_root(&home) {
            return;
        }
        let repo = home.repo("r");
        home.claude_line("s", Some(&repo), &json!("MARK-1"));
        let rules = repo.join(".traceignore");
        fs::write(&rules, "*\n").unwrap();
        home.run(&["init", "--all-repos"]);
        home.run(&["watch", "--once"]);
        assert!(!home.run(&["status"]).contains("NOT complete"));
        fs::write(&rules, "other/\n").unwrap();
        set_mode(&rules, 0o000);
        home.run(&["watch", "--once"]);
        assert!(home.saved_events().is_empty());
        let said = home.run(&["status"]);
        assert!(
            said.contains(&format!("may not open {}", rules.display())),
            "{said}"
        );
        assert!(
            said.contains(&format!("chmod u+r '{}'", rules.display())),
            "{said}"
        );
        set_mode(&rules, 0o644);
        home.run(&["watch", "--once"]);
        assert_eq!(home.saved_events().len(), 1);
    }

    #[test]
    fn a_secret_that_straddles_the_preview_cut_is_scrubbed() {
        let home = Home::new();
        let repo = home.repo("r");
        let body = "MIIEpAIBAAKCAQEA7bq0Zk3v".repeat(60);
        let label = "RSA PRIVATE KEY";
        let pem = format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n");
        let token = ["gh", "p_", &"Zq7Lm2Xc9".repeat(4)].concat();
        let texts = [pem, format!("{} {token} tail", "x".repeat(490))];
        for (i, text) in texts.iter().enumerate() {
            let id = format!("s{i}");
            let result = json!([{ "type": "tool_result", "tool_use_id": "t", "content": text }]);
            home.claude_line(&id, Some(&repo), &result);
        }
        home.run(&["init", "--all-repos"]);
        home.run(&["watch", "--once"]);
        let bodies: Vec<String> = home
            .spooled()
            .iter()
            .flat_map(|b| &b.events)
            .map(|e| e.text_body.clone())
            .collect();
        assert_eq!(bodies.len(), 2);
        for text in bodies {
            assert!(text.contains("[REDACTED:"), "{text}");
            assert!(
                !text.contains("MIIEp") && !text.contains("Zq7Lm2"),
                "{text}"
            );
        }
    }
}
