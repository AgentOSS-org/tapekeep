#[cfg(test)]
#[cfg(unix)]
mod ports;

#[cfg(unix)]
#[cfg(test)]
mod folders_from_the_shell {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Command, Output};

    const VARIABLES: [(&str, &str); 8] = [
        ("CLAUDE_CONFIG_DIR", "claude work"),
        ("CODEX_HOME", "codex"),
        ("COPILOT_HOME", "copilot"),
        ("GEMINI_CLI_HOME", "google"),
        ("GROK_HOME", "grok"),
        ("CLINE_SESSION_DATA_DIR", "cline chats"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CONFIG_HOME", "config"),
    ];

    const ONE_IS_NOT_READ: &str = "
Unwatched Claude Code profile: ~/.claude-1
  Add with: tapekeep harnesses add claude-code ~/.claude-1
";

    fn logs() -> Vec<&'static str> {
        let mut logs = vec![
            "claude work/projects/-work-app/a.jsonl",
            "codex/sessions/2026/12/22/rollout-a.jsonl",
            "copilot/session-state/a/events.jsonl",
            "google/.gemini/tmp/app/chats/session-a.jsonl",
            "google/.cache/.gemini/tmp/app/chats/session-b.jsonl",
            "grok/sessions/app/a/updates.jsonl",
            "cline chats/a/a.messages.json",
            "data/opencode/opencode.db",
            "data/kilo/kilo.db",
            "data/amp/threads/T-a.json",
            "data/goose/sessions/sessions.db",
        ];
        if cfg!(target_os = "linux") {
            logs.extend([
                "config/Cursor/User/globalStorage/state.vscdb",
                "config/Cursor/User/globalStorage/rooveterinaryinc.roo-cline/tasks/1/api_conversation_history.json",
                "config/Code/User/globalStorage/saoudrizwan.claude-dev/tasks/1/api_conversation_history.json",
                "config/Code/User/workspaceStorage/w/chatSessions/a.json",
            ]);
        }
        logs
    }

    fn run(home: &Path, args: &[&str], variables: &[(&str, &str)]) -> String {
        String::from_utf8(output(home, args, variables).stdout).unwrap()
    }

    fn output(home: &Path, args: &[&str], variables: &[(&str, &str)]) -> Output {
        let folders = variables.iter().map(|(name, dir)| (name, home.join(dir)));
        let out = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
            .arg("--config-dir")
            .arg(home.join("own/config"))
            .arg("--state-dir")
            .arg(home.join("own/state"))
            .args(args)
            .current_dir(home)
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .envs(folders)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out
    }

    fn write_chat(folder: &Path) {
        let project = folder.join("projects/-work-app");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("a.jsonl"), "x").unwrap();
    }

    fn found(home: &Path, variables: &[(&str, &str)]) -> Vec<(String, String)> {
        let report = run(home, &["--json", "discover"], variables);
        let report: serde_json::Value = serde_json::from_str(&report).unwrap();
        let text = |v: &serde_json::Value| v.as_str().unwrap().to_string();
        let sources = report["sources"].as_array().unwrap().iter();
        let mut found: Vec<_> = sources
            .map(|s| (text(&s["path"]), text(&s["source_id"])))
            .collect();
        found.sort();
        found
    }

    #[test]
    fn the_service_finds_the_folders_that_only_the_shell_knows() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        for log in logs() {
            let path = home.join(log);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        }
        let in_the_shell = found(home, &VARIABLES);
        assert_eq!(in_the_shell.len(), logs().len(), "{in_the_shell:#?}");
        assert!(found(home, &[]).is_empty());

        run(home, &["service", "install"], &VARIABLES);
        assert_eq!(found(home, &[]), in_the_shell);

        run(
            home,
            &["service", "install"],
            &[("CODEX_HOME", "codex new")],
        );
        assert_eq!(found(home, &[]), in_the_shell);
        let same = [("CODEX_HOME", "codex/")];
        run(home, &["service", "install"], &same);
        let config = fs::read_to_string(home.join("own/config/config.toml")).unwrap();
        assert!(
            config.matches("/codex\"").count() == 1
                && !config.contains("/codex/\"")
                && config.contains("/codex new\""),
            "{config}"
        );
    }

    #[test]
    fn up_keeps_them_too() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let daemon = home.join("tapekeepd");
        fs::write(&daemon, include_str!("fake_tapekeepd.py")).unwrap();
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
        let daemon = daemon.to_str().unwrap();
        let (port, _held) = super::ports::reserve();
        let port = port.to_string();
        let config = || fs::read_to_string(home.join("own/config/config.toml")).unwrap();

        write_chat(&home.join(".claude-1"));
        let up = ["up", "--once", "--tapekeepd", daemon, "--port", &port];
        let said = run(home, &up, &[("CODEX_HOME", "codex")]);
        assert!(config().contains("/codex\""), "{}", config());
        assert!(said.contains(ONE_IS_NOT_READ), "{said}");
        assert!(!config().contains(".claude-1"), "{}", config());
        fs::remove_file(home.join(format!("serving-{port}"))).unwrap();
    }
    #[test]
    fn other_claude_folders_are_named_and_not_added() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let discover = |variables| run(home, &["discover"], variables);
        let status = || run(home, &["status"], &[]);

        write_chat(&home.join(".claude-1"));
        fs::create_dir_all(home.join(".claude-new/projects")).unwrap();
        std::os::unix::fs::symlink(home.join(".claude-1"), home.join(".claude-link")).unwrap();
        for said in [discover(&[]), status()] {
            assert!(said.contains(ONE_IS_NOT_READ), "{said}");
        }
        assert!(
            !discover(&[("CLAUDE_CONFIG_DIR", ".claude-link")]).contains("Unwatched Claude Code")
        );

        write_chat(&home.join(".claude"));
        write_chat(&home.join(".claude-2 b"));
        write_chat(&home.join(".claude-3\u{1b}[31m"));
        let two = format!(
            "
Unwatched Claude Code profiles: ~/.claude-1, ~/.claude-2 b
  Add with: tapekeep harnesses add claude-code ~/.claude-1 '{}'
",
            home.join(".claude-2 b").display()
        );
        for said in [discover(&[]), status()] {
            assert!(said.contains(&two), "{said}");
            assert!(!said.contains('\u{1b}'), "{said:?}");
        }
        for command in [&["--json", "discover"][..], &["--json", "status"]] {
            let report: serde_json::Value = serde_json::from_str(&run(home, command, &[])).unwrap();
            let not_read = report["claude_folders_not_read"].as_array().unwrap();
            assert_eq!(not_read.len(), 3, "{report}");
        }
        assert_eq!(found(home, &[]).len(), 1);

        run(
            home,
            &[
                "harnesses",
                "add",
                "claude-code",
                "~/.claude-1",
                "~/.claude-2 b",
            ],
            &[],
        );
        for said in [discover(&[]), status()] {
            assert!(!said.contains("Unwatched Claude Code"), "{said}");
        }
    }

    #[test]
    fn a_folder_that_does_not_exist_gets_a_note() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        write_chat(&home.join("work"));
        for (option, folder) in [
            ("--claude-dir", "wrok"),
            ("--claude-dir", "~/wrok"),
            ("--harness-dir", "codex=~/wrok"),
        ] {
            let out = output(home, &[option, folder, "discover"], &[]);
            let said = String::from_utf8(out.stderr).unwrap();
            let note = format!(
                "Note: {} does not exist (skipped).",
                home.join("wrok").display()
            );
            assert!(said.contains(&note), "{folder}: {said}");
            assert!(!said.contains("as soon as it appears"), "{folder}: {said}");
        }
        let init_out = output(home, &["--claude-dir", "wrok", "init"], &[]);
        let init_said = String::from_utf8(init_out.stderr).unwrap();
        assert!(
            init_said.contains("Tapekeep reads it as soon as it appears."),
            "{init_said}"
        );
        let out = output(home, &["--claude-dir", "work", "discover"], &[]);
        assert!(out.stderr.is_empty(), "{out:?}");
    }

    #[test]
    fn a_folder_is_saved_with_its_whole_path() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let whole = |name: &str| format!("\"{}\"", home.join(name).display());
        run(home, &["--claude-dir", "one", "service", "install"], &[]);
        run(home, &["harnesses", "add", "claude-code", "two"], &[]);
        let config = || fs::read_to_string(home.join("own/config/config.toml")).unwrap();
        for name in ["one", "two"] {
            assert!(config().contains(&whole(name)), "{}", config());
        }
        run(home, &["harnesses", "remove", "claude-code", "two"], &[]);
        assert!(!config().contains(&whole("two")), "{}", config());
    }
    #[test]
    fn gemini_chats_from_the_mac_sandbox_are_found() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let chat = |folder: &str| {
            let chats = home.join(folder).join("tmp/app/chats");
            fs::create_dir_all(&chats).unwrap();
            fs::write(chats.join("session-a.jsonl"), "x").unwrap();
        };
        for folder in [".gemini", ".cache/.gemini"] {
            chat(folder);
            chat(&format!("google/{folder}"));
        }
        assert_eq!(found(home, &[]).len(), 2);
        run(home, &["harnesses", "add", "gemini-cli", "google"], &[]);
        assert_eq!(found(home, &[]).len(), 4);
        run(
            home,
            &["harnesses", "add", "gemini-cli", "google/.gemini"],
            &[],
        );
        assert_eq!(found(home, &[("GEMINI_CLI_HOME", "google")]).len(), 4);
    }
}
