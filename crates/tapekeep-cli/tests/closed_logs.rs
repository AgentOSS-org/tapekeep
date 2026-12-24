#![allow(clippy::unwrap_used)]

#[cfg(all(test, unix))]
mod closed_logs {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use serde_json::{Value, json};
    use tempfile::TempDir;

    const APPS: &str = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".config"
    };

    struct Home(TempDir);

    impl Home {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn at(&self, path: &str) -> PathBuf {
            self.0.path().join(path)
        }

        fn is_root(&self) -> bool {
            fs::metadata(self.0.path()).unwrap().uid() == 0
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.at(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn claude_log(&self, path: &str) {
            let line = json!({"type": "user", "uuid": path, "sessionId": path, "timestamp": "2026-12-22T10:00:00.000Z",
                "message": {"role": "user", "content": "hello"}});
            self.write(&format!(".claude/projects/{path}"), &format!("{line}\n"));
        }

        fn run(&self, args: &[&str]) -> String {
            let out = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
                .args(args)
                .env_clear()
                .env("HOME", self.0.path())
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {said}");
            said
        }

        fn logs_read(&self) -> u64 {
            let status: Value = serde_json::from_str(&self.run(&["--json", "status"])).unwrap();
            status["queue"]["logs_read"].as_u64().unwrap()
        }
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_closed_place_of_any_tool_is_named_until_it_opens() {
        let home = Home::new();
        if home.is_root() {
            return;
        }
        let cursor = format!("{APPS}/Cursor/User/globalStorage/state.vscdb");
        let vscode = format!("{APPS}/Code/User/workspaceStorage/w/chatSessions/c.json");
        let files = [
            (".codex/sessions/2026/rollout-1.jsonl", "Codex CLI"),
            (".local/share/goose/sessions/sessions.db", "Goose"),
            (".local/share/opencode/opencode.db", "OpenCode"),
            (&cursor, "Cursor"),
            (&vscode, "GitHub Copilot"),
            (".gemini/tmp/p/chats/session-1.json", "Gemini CLI"),
            (
                ".gemini/antigravity/brain/b/.system_generated/logs/transcript.jsonl",
                "Antigravity",
            ),
            (".cline/data/sessions/s/s.messages.json", "Cline"),
            (".pi/agent/sessions/p/1.jsonl", "Pi"),
            (".local/share/amp/threads/T-1.json", "Amp"),
            (".grok/agent-host/sessions/s/session.sqlite", "Grok"),
        ];
        for (file, _) in files {
            home.write(file, "");
        }
        home.run(&["init", "--all-repos"]);
        home.run(&["watch", "--once"]);
        for (file, tool) in files {
            let folders = Path::new(file).ancestors().skip(1);
            let places = folders.take_while(|p| p.components().count() > 1);
            for place in std::iter::once(Path::new(file)).chain(places) {
                let place = home.at(place.to_str().unwrap());
                let mode = fs::metadata(&place).unwrap().permissions().mode();
                set_mode(&place, 0o000);
                let said = home.run(&["doctor"]);
                set_mode(&place, mode);
                let named = format!("may not open {}, so ", place.display());
                let line = said.lines().find(|l| l.contains(&named));
                assert!(
                    line.is_some_and(|l| l.contains(tool)),
                    "{tool} {place:?}: {said}"
                );
                assert!(said.contains(&format!(" '{}'", place.display())), "{said}");
                assert!(!said.contains("Poll errors      : 0"), "{said}");
            }
        }
        assert!(!home.run(&["doctor"]).contains("may not open"));

        for (file, _) in files {
            set_mode(&home.at(file), 0o000);
        }
        let run = home.run(&["watch", "--once"]);
        assert!(!run.contains("could not read"), "{run}");
        let said = home.run(&["status"]);
        assert!(said.contains("Last Poll Errors : 11"), "{said}");
        assert!(!said.contains("could not be read"), "{said}");
        let status: Value = serde_json::from_str(&home.run(&["--json", "status"])).unwrap();
        let logs = status["closed_folders"].as_array().unwrap().iter();
        assert_eq!(logs.map(|f| f["files"].as_u64().unwrap()).sum::<u64>(), 11);
    }

    #[test]
    fn a_database_with_a_closed_side_file_gets_a_command_that_opens_it() {
        let home = Home::new();
        if home.is_root() {
            return;
        }
        let database = ".local/share/goose/sessions/sessions.db";
        home.write(database, "");
        for (closed, opened) in [
            (vec!["-wal"], "sessions.db-wal"),
            (vec!["", "-wal", "-shm"], "sessions"),
        ] {
            for suffix in &closed {
                let file = format!("{database}{suffix}");
                home.write(&file, "");
                set_mode(&home.at(&file), 0o000);
            }
            let said = home.run(&["doctor"]);
            for suffix in &closed {
                set_mode(&home.at(&format!("{database}{suffix}")), 0o600);
            }
            assert!(said.contains(&format!("/{opened}'")), "{said}");
            assert!(said.contains("Goose"), "{said}");
            assert!(said.contains("chmod ") && !said.contains("sudo"), "{said}");
        }
    }

    #[test]
    fn chats_come_in_by_themselves_once_their_place_opens() {
        let home = Home::new();
        if home.is_root() {
            return;
        }
        home.claude_log("p1/a.jsonl");
        home.claude_log("p2/b.jsonl");
        home.claude_log("p2/c.jsonl");
        home.run(&["init", "--all-repos"]);
        let mut read = 0;
        for (place, mode, now_read) in [
            (".claude", 0o755, 0),
            (".claude/projects/p2", 0o755, 1),
            (".claude/projects/p2/b.jsonl", 0o600, 2),
        ] {
            let path = home.at(place);
            set_mode(&path, 0o000);
            for _ in 0..2 {
                home.run(&["watch", "--once"]);
                assert_eq!(home.logs_read(), now_read, "{place}");
                let said = home.run(&["status"]);
                assert!(
                    said.contains(&format!("may not open {}, so ", path.display())),
                    "{said}"
                );
                assert!(said.contains("Last Poll Errors : 1"), "{said}");
                assert!(!said.contains("could not be read"), "{said}");
                assert!(!said.contains("everything read so far"), "{said}");
            }
            set_mode(&path, mode);
            read = now_read;
        }
        home.run(&["watch", "--once"]);
        assert_eq!((read, home.logs_read()), (2, 3));
        let said = home.run(&["status"]);
        assert!(
            said.contains("everything read so far is in the archive")
                || !said.contains("NOT complete"),
            "{said}"
        );
        assert!(said.contains("Last Poll Errors : 0"), "{said}");
    }

    #[test]
    fn a_place_the_user_left_out_and_a_missing_one_are_not_named() {
        let home = Home::new();
        if home.is_root() {
            return;
        }
        home.claude_log("private/a.jsonl");
        home.run(&["init", "--all-repos"]);
        let closed = home.at(".claude/projects/private");
        home.write(".config/tapekeep/traceignore", "private\n");
        set_mode(&closed, 0o000);
        home.run(&["watch", "--once"]);
        let said = home.run(&["status"]) + &home.run(&["doctor"]);
        set_mode(&closed, 0o755);
        assert!(!said.contains("may not open"), "{said}");
    }
}
