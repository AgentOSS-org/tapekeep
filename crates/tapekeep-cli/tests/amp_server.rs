#[cfg(test)]
#[cfg(unix)]
mod amp_server {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    use chrono::{DateTime, SecondsFormat, Utc};
    use serde_json::{Value, json};
    use tapekeep_schema::{BatchEnvelope, EventRecord, zstd_decompress_bounded};
    use tapekeep_spool::{Answer, Collector, Limits};
    use tempfile::TempDir;

    const HERE: &str = "0a1b2c3d-aaaa-bbbb-cccc-0123456789ab";

    struct Home(TempDir);

    struct Chat {
        id: String,
        asked: DateTime<Utc>,
        changed: DateTime<Utc>,
        state: &'static str,
        messages: Vec<Value>,
        folder: Option<PathBuf>,
        made_on: &'static str,
    }

    fn iso(at: DateTime<Utc>) -> String {
        at.to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    fn ago(minutes: u64) -> DateTime<Utc> {
        Utc::now() - Duration::from_secs(minutes * 60)
    }

    fn asks(text: &str) -> Value {
        json!({"role": "user", "content": [{"type": "text", "text": text}]})
    }

    fn answers(text: &str) -> Value {
        json!({"role": "assistant", "content": [{"type": "text", "text": text}], "usage": {
            "model": "mock", "timestamp": iso(ago(2000)), "inputTokens": 10, "outputTokens": 5}})
    }

    impl Chat {
        fn new(n: usize) -> Self {
            Self {
                id: format!("T-{n:08}-aaaa"),
                asked: ago(3000),
                changed: ago(2990),
                state: "idle",
                messages: vec![
                    asks(&format!("question {n}")),
                    answers(&format!("answer {n}")),
                ],
                folder: None,
                made_on: HERE,
            }
        }
    }

    impl Home {
        fn new(setting: &str) -> Self {
            let home = Self(tempfile::tempdir().unwrap());
            for dir in [
                "amp-server",
                ".local/bin",
                ".local/share/amp",
                ".config/tapekeep",
            ] {
                fs::create_dir_all(home.at(dir)).unwrap();
            }
            let program = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pretend-amp");
            std::os::unix::fs::symlink(program, home.at(".local/bin/amp")).unwrap();
            fs::write(home.at(".local/share/amp/secrets.json"), "{}").unwrap();
            let device = json!({"installationID": HERE}).to_string();
            fs::write(home.at(".local/share/amp/device-id.json"), device).unwrap();
            if !setting.is_empty() {
                home.run(&["amp", setting]);
            }
            home
        }

        fn at(&self, rel: &str) -> PathBuf {
            self.0.path().join(rel)
        }

        fn server_has(&self, chats: &[Chat]) {
            for (page, listed) in chats.chunks(100).chain([&[][..]]).enumerate() {
                let listed: Vec<Value> = listed
                    .iter()
                    .map(|c| json!({"id": c.id, "title": "t", "updated": iso(c.asked)}))
                    .collect();
                let file = self.at(&format!("amp-server/list-{}", page * 100));
                fs::write(file, json!(listed).to_string()).unwrap();
            }
            for chat in chats {
                let thread = json!({
                    "v": 34, "id": chat.id, "created": ago(3000).timestamp_millis(),
                    "updatedAt": iso(chat.changed), "messages": chat.messages,
                    "meta": {"lastKnownAgentState": {"state": chat.state}},
                    "env": {"initial": {"platform": {"installationID": chat.made_on}, "trees": chat.folder.iter()
                        .map(|f| json!({"uri": format!("file://{}", f.display())}))
                        .collect::<Vec<_>>()}},
                });
                let file = self.at("amp-server").join(&chat.id);
                fs::write(file, thread.to_string()).unwrap();
            }
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_tapekeep"));
            cmd.args(args)
                .env_clear()
                .env("HOME", self.0.path())
                .env("PATH", "/usr/bin:/bin");
            cmd
        }

        fn run(&self, args: &[&str]) -> String {
            let out = self.command(args).output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {said}");
            String::from_utf8(out.stdout).unwrap() + &said
        }

        fn collect(&self) -> Vec<String> {
            self.run(&["watch", "--once", "--all-repos"]);
            let left = fs::read_dir(self.at(".local/state/tapekeep")).unwrap();
            let left = left.map(|e| e.unwrap().file_name().into_string().unwrap());
            let left: Vec<_> = left.filter(|n| n.starts_with("amp-chats-")).collect();
            assert!(left.is_empty(), "{left:?}");
            self.calls()
        }

        fn calls_so_far(&self) -> Vec<String> {
            let calls = fs::read_to_string(self.at("amp-server/calls")).unwrap_or_default();
            calls.lines().map(str::to_string).collect()
        }

        fn calls(&self) -> Vec<String> {
            let calls = self.calls_so_far();
            let _ = fs::remove_file(self.at("amp-server/calls"));
            calls
        }

        fn amp_line(&self) -> String {
            let status = self.run(&["status"]);
            let line = status.lines().find(|l| l.starts_with("Amp "));
            line.unwrap_or_default().to_string()
        }

        fn saved(&self) -> Vec<EventRecord> {
            let state = self.at(".local/state/tapekeep");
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
            let mut events = Vec::new();
            while let Some(upload) = queue.next_upload("", 0).unwrap() {
                let raw = zstd_decompress_bounded(&upload.payload, 64 << 20, 10_000).unwrap();
                let batch: BatchEnvelope = serde_json::from_slice(&raw).unwrap();
                events.extend(batch.events);
                let later = Answer::TryLater {
                    reason: String::new(),
                    after: None,
                };
                queue.settle(&upload, later, 0).unwrap();
            }
            events
        }

        fn has_saved(&self, text: &str) -> usize {
            let saved = self.saved();
            let raw = saved.iter().map(|e| serde_json::to_string(e).unwrap());
            raw.filter(|e| e.contains(text)).count()
        }
    }

    fn exports(calls: &[String]) -> usize {
        calls.iter().filter(|c| c.contains("export")).count()
    }

    #[test]
    fn every_page_of_chats_is_fetched_once_and_then_only_the_one_that_changed() {
        let home = Home::new("on");
        let mut chats: Vec<Chat> = (0..230).map(Chat::new).collect();
        home.server_has(&chats);
        let calls = home.collect();
        assert_eq!(exports(&calls), 230);
        assert_eq!(calls.len(), 233);
        let list = format!(
            "1 threads list --json --include-archived --installation-id {HERE} --limit 100 --offset 0"
        );
        assert_eq!(calls[0], list);
        for n in [0, 99, 100, 229] {
            assert_eq!(home.has_saved(&format!("answer {n}\"")), 1, "{n}");
        }
        assert!(
            home.amp_line()
                .ends_with("230 chats on Amp's server, all fetched")
        );
        assert_eq!(exports(&home.collect()), 0);

        let before = home.saved().len();
        chats[7].asked = ago(100);
        chats[7].changed = ago(99);
        chats[7].messages.push(asks("one more question"));
        chats[7].messages.push(answers("one more answer"));
        home.server_has(&chats);
        assert_eq!(exports(&home.collect()), 1);
        assert_eq!(home.has_saved("one more answer"), 1);
        let all = home.saved();
        let different: BTreeSet<_> = all.iter().map(|e| &e.event_uid).collect();
        assert_eq!(different.len(), all.len());
        assert_eq!(all.len(), before + 2);
    }

    #[test]
    fn an_answer_that_comes_later_is_saved_although_the_date_in_the_list_stays() {
        let home = Home::new("on");
        let mut chat = Chat::new(1);
        chat.asked = ago(2);
        chat.changed = ago(1);
        chat.state = "running";
        let answer = chat.messages.pop().unwrap();
        chat.messages
            .push(json!({"role": "assistant", "content": []}));
        home.server_has(std::slice::from_ref(&chat));
        let said = home.run(&["watch", "--once", "--all-repos"]);
        assert!(
            said.contains("1 message may still be being written"),
            "{said}"
        );
        home.calls();
        assert_eq!(home.has_saved("question 1"), 1);

        chat.messages[1] = answer;
        chat.state = "idle";
        home.server_has(std::slice::from_ref(&chat));
        assert_eq!(exports(&home.collect()), 1);
        assert_eq!(home.has_saved("answer 1"), 1);

        chat.changed = ago(30);
        home.server_has(std::slice::from_ref(&chat));
        assert_eq!(exports(&home.collect()), 1);
        assert_eq!(exports(&home.collect()), 0);
        assert_eq!(home.has_saved("question 1"), 1);
    }

    #[test]
    fn amp_is_only_started_after_a_yes_and_never_to_look_around() {
        let home = Home::new("");
        home.server_has(&[Chat::new(1)]);
        assert_eq!(home.collect(), Vec::<String>::new());
        assert!(home.amp_line().contains("tapekeep amp on"));

        home.run(&["amp", "off"]);
        assert_eq!(home.collect(), Vec::<String>::new());
        assert!(home.amp_line().contains("as you chose"));

        home.run(&["amp", "on"]);
        let found = home.run(&["discover"]);
        assert!(found.contains("Amp keeps its chats on its own server"));
        for args in [&["discover", "--json"][..], &["audit"], &["preview"]] {
            home.run(args);
        }
        home.run(&["status"]);
        assert_eq!(home.calls(), Vec::<String>::new());
        assert_eq!(exports(&home.collect()), 1);
        assert_eq!(home.has_saved("answer 1"), 1);
    }

    #[test]
    fn without_amp_or_a_sign_in_the_other_tools_go_on_and_status_says_why() {
        let home = Home::new("on");
        home.server_has(&[Chat::new(1)]);
        let project = home.at(".claude/projects/p");
        fs::create_dir_all(&project).unwrap();
        let line = json!({"type": "user", "uuid": "u", "sessionId": "s",
            "timestamp": iso(ago(50)), "message": {"role": "user", "content": "claude is here"}});
        fs::write(project.join("s.jsonl"), format!("{line}\n")).unwrap();

        fs::rename(home.at(".local/share/amp/secrets.json"), home.at("away")).unwrap();
        assert_eq!(home.collect(), Vec::<String>::new());
        assert_eq!(home.has_saved("claude is here"), 1);
        assert!(home.amp_line().contains("amp is not signed in"));

        fs::rename(home.at("away"), home.at(".local/share/amp/secrets.json")).unwrap();
        let refusal = "Error: Invalid or missing API key. Run 'amp login' to authenticate.\n";
        fs::write(home.at("amp-server/fails"), refusal).unwrap();
        assert_eq!(home.collect().len(), 1);
        assert!(
            home.amp_line()
                .contains("amp says: Invalid or missing API key.")
        );

        fs::remove_file(home.at(".local/bin/amp")).unwrap();
        assert_eq!(home.collect(), Vec::<String>::new());
        assert!(home.amp_line().contains("local/bin/amp is gone"));
    }

    #[test]
    fn rubbish_from_amp_is_not_saved_and_does_not_stop_the_other_chats() {
        let home = Home::new("on");
        let chats: Vec<Chat> = (0..3).map(Chat::new).collect();
        home.server_has(&chats);
        fs::write(home.at("amp-server").join(&chats[0].id), "Update found! {").unwrap();
        home.collect();
        assert_eq!(home.has_saved("answer 1"), 1);
        assert_eq!(home.has_saved("answer 2"), 1);
        assert!(
            home.amp_line()
                .contains("T-00000000-aaaa: amp printed something")
        );

        home.server_has(&chats);
        assert_eq!(exports(&home.collect()), 1);
        assert_eq!(home.has_saved("answer 0"), 1);

        for list in [
            "",
            "Welcome to Amp",
            r#"[{"id": "--help", "updated": "2026-12-22T10:00:00Z"}]"#,
        ] {
            fs::write(home.at("amp-server/list-0"), list).unwrap();
            assert_eq!(home.collect().len(), 1);
            assert!(home.amp_line().contains("not a list of chats"), "{list}");
        }
    }

    #[test]
    fn a_chat_that_is_also_on_the_disk_is_saved_once() {
        let home = Home::new("on");
        let chat = Chat::new(1);
        home.server_has(std::slice::from_ref(&chat));
        let threads = home.at(".local/share/amp/threads");
        fs::create_dir_all(&threads).unwrap();
        let on_disk = threads.join(format!("{}.json", chat.id));
        fs::copy(home.at("amp-server").join(&chat.id), on_disk).unwrap();
        let mut chat = chat;
        for (n, message) in chat.messages.iter_mut().enumerate() {
            message["protocolMessageID"] = json!(format!("M-{n}"));
        }
        chat.messages.push(asks("only on the server"));
        home.server_has(std::slice::from_ref(&chat));
        home.collect();
        let all = home.saved();
        let different: BTreeSet<_> = all.iter().map(|e| &e.event_uid).collect();
        assert_eq!(different.len(), 3);
    }

    #[test]
    fn a_file_left_by_a_killed_tapekeep_is_removed() {
        let home = Home::new("on");
        home.server_has(&[]);
        home.collect();
        let left = home.at(".local/state/tapekeep/amp-chats-T-1.json");
        fs::write(&left, "{}").unwrap();
        home.collect();
        assert!(!left.exists());
    }

    #[test]
    fn only_chats_of_allowed_repos_are_saved_and_a_new_permission_brings_the_rest() {
        let home = Home::new("on");
        let mut chats: Vec<Chat> = (0..3).map(Chat::new).collect();
        for (chat, name) in chats.iter_mut().zip(["open", "secret"]) {
            let repo = home.at(name);
            fs::create_dir_all(repo.join(".git")).unwrap();
            let config = format!("[remote \"origin\"]\n\turl = git@github.com:acme/{name}.git\n");
            fs::write(repo.join(".git/config"), config).unwrap();
            chat.folder = Some(repo);
        }
        home.server_has(&chats);
        home.run(&["init", "--allow-repo", "github.com/acme/open"]);
        home.run(&["watch", "--once"]);
        assert_eq!(home.has_saved("answer 0"), 1);
        assert_eq!(home.has_saved("answer 1"), 0);
        assert_eq!(home.has_saved("answer 2"), 0);
        assert!(
            home.amp_line()
                .contains("2 not saved because of your allowlist")
        );
        home.calls();
        home.run(&["watch", "--once"]);
        assert!(!home.calls().iter().any(|c| c.contains("export T-00000000")));

        home.run(&[
            "init",
            "--allow-repo",
            "github.com/acme/open",
            "--allow-repo",
            "github.com/acme/secret",
        ]);
        home.run(&["watch", "--once"]);
        assert_eq!(home.has_saved("answer 0"), 1);
        assert_eq!(home.has_saved("answer 1"), 1);
        assert_eq!(home.has_saved("answer 2"), 0);
    }

    #[test]
    fn switching_off_ends_a_running_round_and_deletes_what_a_killed_one_left() {
        let home = Home::new("on");
        let chats: Vec<Chat> = (0..30).map(Chat::new).collect();
        home.server_has(&chats);
        fs::write(home.at("amp-server/before"), "sleep 0.2\n").unwrap();
        let mut watch = home
            .command(&["watch", "--once", "--all-repos"])
            .spawn()
            .unwrap();
        while exports(&home.calls_so_far()) < 2 {
            thread::sleep(Duration::from_millis(10));
        }
        let left = home.at(".local/state/tapekeep/amp-chats-T-1.json");
        fs::write(&left, "{}").unwrap();
        home.run(&["amp", "off"]);
        assert!(!left.exists());
        assert!(watch.wait().unwrap().success());
        assert!(exports(&home.calls()) < 10);
    }

    #[test]
    fn broken_chats_at_the_top_do_not_keep_the_others_waiting() {
        let home = Home::new("on");
        let chats: Vec<Chat> = (0..5).map(Chat::new).collect();
        home.server_has(&chats);
        let refuse = "case \"$3\" in *0-aaaa|*1-aaaa) echo broken >&2; exit 1 ;; esac\n";
        fs::write(home.at("amp-server/before"), refuse).unwrap();
        home.collect();
        home.collect();
        for n in 2..5 {
            assert_eq!(home.has_saved(&format!("answer {n}")), 1, "{n}");
        }
        assert!(home.amp_line().contains("NOT complete"));
    }

    #[test]
    fn a_chat_in_a_closed_folder_is_named_and_arrives_when_the_folder_opens() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let home = Home::new("on");
        if fs::metadata(home.0.path()).unwrap().uid() == 0 {
            return;
        }
        let closed = home.at("closed");
        fs::create_dir(&closed).unwrap();
        let open_to = |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode));
        let mut chat = Chat::new(1);
        chat.folder = Some(closed.clone());
        home.server_has(&[chat, Chat::new(2)]);
        open_to(0o000).unwrap();
        home.collect();
        assert_eq!(
            (home.has_saved("answer 1"), home.has_saved("answer 2")),
            (0, 1)
        );
        let status = home.run(&["status"]);
        assert!(status.contains("1 chat is not saved"), "{status}");
        assert!(
            status.contains(&format!("chmod u+rx '{}'", closed.display())),
            "{status}"
        );
        assert!(
            home.amp_line()
                .contains("1 not saved because Tapekeep may not open")
        );
        open_to(0o755).unwrap();
        home.collect();
        assert_eq!(home.has_saved("answer 1"), 1);
        assert!(!home.run(&["status"]).contains("not saved"));
    }

    #[test]
    fn a_list_without_an_end_leaves_time_for_the_other_tools() {
        let home = Home::new("on");
        let many = r#"[ "$2" = list ] && { while [ "$1" != --offset ]; do shift; done
            printf '['; n=$2; while [ $n -lt $(($2 + 99)) ]; do
            printf '{"id":"T-%s","updated":"2026-12-22T10:00:00Z"},' $n; n=$((n + 1)); done
            printf '{"id":"T-%s","updated":"2026-12-22T10:00:00Z"}]' $n; exit; }
            "#;
        fs::write(home.at("amp-server/before"), many).unwrap();
        fs::write(home.at("amp-server/T-0"), "rubbish").unwrap();
        let mut watch = home.command(&["watch", "--all-repos"]).spawn().unwrap();
        let end = Instant::now() + Duration::from_secs(60);
        while !home.at(".local/state/tapekeep/amp-chats.json").exists() && Instant::now() < end {
            thread::sleep(Duration::from_millis(100));
        }
        let line = home.amp_line();
        Command::new("kill")
            .args(["-TERM", &watch.id().to_string()])
            .status()
            .unwrap();
        assert!(watch.wait().unwrap().success());
        assert!(line.contains("NOT complete"), "{line}");
    }

    #[test]
    fn a_key_in_an_error_is_hidden_and_long_warnings_do_no_harm() {
        let home = Home::new("on");
        home.server_has(&[Chat::new(1)]);
        fs::write(
            home.at("amp-server/before"),
            "head -c 800000 /dev/zero | tr '\\0' w >&2\n",
        )
        .unwrap();
        home.collect();
        assert_eq!(home.has_saved("answer 1"), 1);

        let refusal = "Error: Invalid API key sgamp_user_01ABCDEF_0123456789\n";
        fs::write(home.at("amp-server/fails"), refusal).unwrap();
        home.collect();
        let line = home.amp_line();
        let file = fs::read_to_string(home.at(".local/state/tapekeep/amp-chats.json")).unwrap();
        assert!(line.contains("Invalid API key [removed]"), "{line}");
        assert!(!file.contains("sgamp"), "{file}");
    }

    #[test]
    fn a_chat_that_another_computer_made_is_not_saved() {
        let home = Home::new("on");
        let mut chats: Vec<Chat> = (0..2).map(Chat::new).collect();
        chats[0].made_on = "ffffffff-aaaa-bbbb-cccc-0123456789ab";
        home.server_has(&chats);
        home.collect();
        assert_eq!(home.has_saved("answer 0"), 0);
        assert_eq!(home.has_saved("answer 1"), 1);
        assert!(
            home.amp_line()
                .contains("1 not saved because another computer made them")
        );
    }

    #[test]
    fn after_an_edited_question_both_answers_are_saved() {
        let home = Home::new("on");
        let mut chat = Chat::new(1);
        for (id, texts) in [("M-a", None), ("M-b", Some(("edited", "another answer")))] {
            if let Some((question, answer)) = texts {
                chat.messages = vec![asks(question), answers(answer)];
                chat.asked = ago(100);
            }
            for (n, message) in chat.messages.iter_mut().enumerate() {
                message["protocolMessageID"] = json!(format!("{id}{n}"));
            }
            home.server_has(std::slice::from_ref(&chat));
            home.collect();
        }
        for text in ["question 1", "answer 1", "edited", "another answer"] {
            assert_eq!(home.has_saved(text), 1, "{text}");
        }
    }
}
