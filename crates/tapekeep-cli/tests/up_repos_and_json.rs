#[cfg(test)]
#[cfg(unix)]
mod ports;

#[cfg(unix)]
#[cfg(test)]
mod up_repos_and_json {
    use std::fs;
    use std::io::Write;
    use std::net::UdpSocket;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::{Command, Output, Stdio};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tempfile::TempDir;

    const LIST: [&str; 3] = ["init", "--allow-repo", "github.com/acme/billing"];

    const NO_SERVER: &str = "#!/bin/sh
case \"$3\" in
init) printf %s \"$TAPEKEEP_INIT_PASSWORD\" > \"$HOME/password-set\"; : > \"$2\" ;;
*) exit 1 ;;
esac
";

    struct Home {
        dir: TempDir,
        port: u16,
        _held: UdpSocket,
    }

    impl Home {
        fn new(daemon: &str) -> Self {
            let (port, held) = super::ports::reserve();
            let home = Self {
                dir: tempfile::tempdir().unwrap(),
                port,
                _held: held,
            };
            // why: a real service manager would start services for the person who runs the tests
            let refuses = "#!/bin/sh\nexit 1\n";
            for (name, text) in [
                ("tapekeepd", daemon),
                ("systemctl", refuses),
                ("launchctl", refuses),
            ] {
                fs::write(home.path(name), text).unwrap();
                fs::set_permissions(home.path(name), fs::Permissions::from_mode(0o755)).unwrap();
            }
            home
        }

        fn with_two_repos() -> Self {
            let home = Self::new(include_str!("fake_tapekeepd.py"));
            for name in ["billing", "other"] {
                let repo = home.path("src").join(name);
                fs::create_dir_all(repo.join(".git")).unwrap();
                let config =
                    format!("[remote \"origin\"]\n\turl = git@github.com:acme/{name}.git\n");
                fs::write(repo.join(".git/config"), config).unwrap();
                let chat = json!({
                    "type": "user", "uuid": name, "sessionId": name, "cwd": repo,
                    "timestamp": "2026-12-20T10:00:00.000Z",
                    "message": { "role": "user", "content": "hello" },
                });
                let project = home.path(".claude/projects/p");
                fs::create_dir_all(&project).unwrap();
                fs::write(project.join(format!("{name}.jsonl")), format!("{chat}\n")).unwrap();
            }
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
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", self.dir.path().display()),
                )
                .output()
                .unwrap()
        }

        fn up(&self, more: &[&str]) -> Output {
            let (port, daemon) = (self.port.to_string(), self.path("tapekeepd"));
            let args = ["up", "--port", &port, "--tapekeepd"];
            self.run(&[&args[..], &[daemon.to_str().unwrap()], more].concat())
        }

        fn up_once_json(&self) -> Value {
            let out = self.up(&["--once", "--json"]);
            assert!(out.status.success(), "{out:?}");
            serde_json::from_slice(&out.stdout).unwrap()
        }

        fn config(&self) -> String {
            fs::read_to_string(self.path(".config/tapekeep/config.toml")).unwrap()
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            // why: the stand-in for tapekeepd ends when its file is gone
            let _ = fs::remove_file(self.path(&format!("serving-{}", self.port)));
        }
    }

    #[test]
    fn up_keeps_the_repo_list_and_imports_nothing_else() {
        let home = Home::with_two_repos();
        assert!(home.run(&LIST).status.success());
        let answer = home.up_once_json();
        assert_eq!(answer["import"]["events"], 1, "{answer}");
        assert_eq!(answer["import"]["logs"], 1, "{answer}");
        assert_eq!(answer["capture_all_repos"], false);
        assert_eq!(answer["allowed_repos"], json!(["github.com/acme/billing"]));

        let again = home.up(&["--once"]);
        let shown = String::from_utf8(again.stdout).unwrap();
        let policy = "  Repos    : opt-in allowlist (github.com/acme/billing)\n";
        assert!(shown.contains(policy), "{shown}");
        let config = home.config();
        assert!(config.contains("capture_all_repos = false"), "{config}");
        assert!(config.contains("github.com/acme/billing"), "{config}");

        assert!(home.run(&["init", "--all-repos"]).status.success());
        let answer = home.up_once_json();
        assert_eq!(answer["import"]["events"], 1, "the other repo: {answer}");
        assert_eq!(answer["capture_all_repos"], true);
    }

    #[test]
    fn up_without_a_repo_list_imports_every_repo() {
        for init in [None, Some(&["init"][..])] {
            let home = Home::with_two_repos();
            if let Some(init) = init {
                assert!(home.run(init).status.success());
            }
            let answer = home.up_once_json();
            assert_eq!(answer["import"]["events"], 2, "{answer}");
            assert_eq!(answer["capture_all_repos"], true);
            assert!(home.config().contains("capture_all_repos = true"));
        }
    }

    #[test]
    fn json_of_a_first_and_a_later_start_is_one_object() {
        let home = Home::with_two_repos();
        let first = home.up_once_json();
        assert_eq!(first["completed"], true);
        assert_eq!(first["url"], format!("http://127.0.0.1:{}", home.port));
        assert_eq!(first["sign_in"]["handle"], "tester");
        let password = first["sign_in"]["password"].as_str().unwrap();
        assert!(password.starts_with("tk-"), "{first}");
        let reset = first["sign_in"]["reset_command"].as_str().unwrap();
        assert!(reset.contains("reset-password"), "{first}");

        let later = home.up_once_json();
        assert_eq!(later["sign_in"], Value::Null);
        assert_eq!(later["server"]["started_pid"], Value::Null);
    }

    #[test]
    fn json_of_a_failed_first_start_still_holds_the_password() {
        let home = Home::new(NO_SERVER);
        let out = home.up(&["--once", "--json"]);
        assert!(!out.status.success());
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        let password = fs::read_to_string(home.path("password-set")).unwrap();
        assert_eq!(answer["completed"], false);
        assert_eq!(answer["sign_in"]["password"], password);
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert!(error["error"]["code"].is_string(), "{error}");
    }

    #[test]
    fn json_of_a_plain_up_is_one_object_and_names_the_recorder() {
        let home = Home::with_two_repos();
        let out = home.up(&["--json"]);
        assert!(out.status.success(), "{out:?}");
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["completed"], true);
        assert_eq!(answer["import"]["events"], 2, "{answer}");
        assert_eq!(answer["recording_in_background"], true);
        assert!(answer["watcher_pid"].is_u64(), "{answer}");
        assert!(answer["sign_in"]["password"].is_string(), "{answer}");
        assert_eq!(answer["services"], json!([]));
        let down = home.run(&["down", "--json"]);
        let down: Value = serde_json::from_slice(&down.stdout).unwrap();
        assert_eq!(down["stopped_watcher_pid"], answer["watcher_pid"]);
    }

    #[test]
    fn json_of_a_failed_plain_up_still_holds_the_password() {
        let home = Home::new(NO_SERVER);
        let out = home.up(&["--json"]);
        assert!(!out.status.success());
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["completed"], false);
        assert!(answer["sign_in"]["password"].is_string(), "{answer}");
    }

    #[test]
    fn the_options_that_are_gone_are_refused() {
        let home = Home::new(NO_SERVER);
        for gone in ["--background", "--foreground", "--otlp-listen=127.0.0.1:0"] {
            let out = home.up(&[gone]);
            assert_eq!(out.status.code(), Some(2), "{out:?}");
        }
        assert!(!home.path("password-set").exists());
    }

    #[test]
    fn init_json_and_policy_preservation_work_cleanly() {
        let home = Home::new(NO_SERVER);
        let out = home.run(&["init", "--allow-repo", "github.com/nikhil/demo", "--json"]);
        assert!(out.status.success(), "{out:?}");
        let first: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(first["capture_all_repos"], false);
        assert_eq!(first["allowed_repos"], json!(["github.com/nikhil/demo"]));
        assert!(
            first["config_path"]
                .as_str()
                .unwrap()
                .ends_with("config.toml")
        );

        let out = home.run(&["init", "--all-repos", "--namespace", "work", "--json"]);
        assert!(out.status.success(), "{out:?}");
        let second: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(second["capture_all_repos"], true);
        assert_eq!(second["namespace"], "work");

        let out = home.run(&["init", "--namespace", "test_ro", "--json"]);
        assert!(out.status.success(), "{out:?}");
        let third: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            third["capture_all_repos"], true,
            "re-running init without repo flags must preserve capture_all_repos"
        );
        assert_eq!(third["namespace"], "test_ro");

        let out = home.run(&["init", "--allow-repo", "github.com/acme/api", "--json"]);
        assert!(out.status.success(), "{out:?}");
        let fourth: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(fourth["capture_all_repos"], false);
        assert_eq!(fourth["allowed_repos"], json!(["github.com/acme/api"]));
    }

    #[test]
    fn non_json_commands_reject_json_flag_with_structured_error() {
        let home = Home::new(NO_SERVER);
        for args in [
            &["completions", "bash", "--json"][..],
            &["demo", "--json"][..],
            &["watch", "--json"][..],
        ] {
            let out = home.run(args);
            assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
            assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
            let err: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(err["error"]["code"], "E_INVALID_INPUT", "{args:?}: {err}");
        }
    }

    #[test]
    fn ingest_flush_wakes_running_watcher_and_drains_synchronously() {
        let home = Home::with_two_repos();
        let up = home.up(&["--interval-secs", "60", "--json"]);
        assert!(up.status.success(), "{up:?}");

        let run_ingest = |args: &[&str], payload: &str| {
            let mut child = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
                .args(args)
                .env_clear()
                .env("HOME", home.dir.path())
                .env("USER", "tester")
                .env("PATH", "/usr/bin:/bin")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };

        let line1 = "{\"session_id\":\"flush-1\",\"timestamp\":\"2026-12-30T10:00:00Z\",\"role\":\"user\",\"content\":\"hello\"}\n";
        let began = Instant::now();
        let out = run_ingest(&["ingest", "--flush"], line1);
        let took = began.elapsed();
        assert!(out.status.success(), "{out:?}");
        assert!(
            took < Duration::from_secs(10),
            "flush should wake the 60s watcher promptly, took {took:?}"
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            stdout.contains("Flushed via the running Tapekeep watcher."),
            "{stdout}"
        );
        assert!(!stdout.contains("still to upload"), "{stdout}");

        let line2 = "{\"session_id\":\"flush-2\",\"timestamp\":\"2026-12-30T10:00:01Z\",\"role\":\"user\",\"content\":\"world\"}\n";
        let out = run_ingest(&["ingest", "--flush", "--json"], line2);
        assert!(out.status.success(), "{out:?}");
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["waiting_uploads"], 0, "{answer}");
        assert_eq!(answer["flushed_by_watcher"], true, "{answer}");

        let down = home.run(&["down"]);
        assert!(down.status.success(), "{down:?}");
    }

    #[test]
    fn up_once_plain_output_explains_server_stays_running() {
        let home = Home::with_two_repos();
        let out = home.up(&["--once"]);
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            stdout.contains(
                "Recording: off (--once; local archive server stays running until `tapekeep down`)"
            ),
            "{stdout}"
        );
    }
}
