#[cfg(test)]
mod connect_tokens {
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::process::{Command, Output};

    fn fake_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let scope = if request.contains("tk_ing_") {
                    "ingest"
                } else {
                    "read"
                };
                let body = format!(r#"{{"actor_handle":"alice","token_scope":"{scope}"}}"#);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        url
    }

    fn connect(home: &Path, url: &str, tokens: &[&str]) -> Output {
        run(
            home,
            &[
                &["connect", "--no-service", "--all-repos", "--url", url],
                tokens,
            ]
            .concat(),
        )
    }

    fn run(home: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tapekeep"))
            .args(args)
            .env_clear()
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("CODEX_HOME", home.join("codex work"))
            .env("PATH", "/usr/bin:/bin")
            // why: Windows opens no network connection without it
            .env(
                "SystemRoot",
                std::env::var_os("SystemRoot").unwrap_or_default(),
            )
            .output()
            .unwrap()
    }

    #[test]
    fn one_command_saves_both_tokens_for_one_server() {
        let home = tempfile::tempdir().unwrap();
        let saved =
            || fs::read_to_string(home.path().join(".config/tapekeep/config.toml")).unwrap();
        let first = fake_server();

        let both = ["--token", "tk_ing_a", "--read-token", "tk_rd_a"];
        let out = connect(home.path(), &first, &both);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(saved().contains("tk_ing_a") && saved().contains("tk_rd_a"));
        assert!(
            saved().contains("codex work"),
            "the service needs this folder"
        );

        assert!(
            connect(home.path(), &first, &["--token", "tk_ing_b"])
                .status
                .success()
        );
        assert!(saved().contains("tk_ing_b") && saved().contains("tk_rd_a"));

        let out = connect(home.path(), &fake_server(), &["--token", "tk_ing_c"]);
        assert!(
            !saved().contains("tk_rd_a"),
            "kept another server's read token"
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("tapekeep login --read-token"));
    }

    #[test]
    fn an_upload_token_is_not_accepted_as_read_token() {
        let home = tempfile::tempdir().unwrap();
        let swapped = ["--token", "tk_ing_a", "--read-token", "tk_ing_b"];
        let out = connect(home.path(), &fake_server(), &swapped);
        assert!(!out.status.success());
        assert!(!home.path().join(".config/tapekeep/config.toml").exists());
    }

    #[test]
    fn only_the_option_changes_the_namespace_and_says_what_that_means() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".config/tapekeep/config.toml");
        let first = run(home.path(), &["init", "--all-repos"]);
        assert!(first.status.success());
        let own = fs::read_to_string(&config)
            .unwrap()
            .replace("namespace = \"default\"", "namespace = \"local\"");
        let (server, other) = (fake_server(), fake_server());
        let token = "token = \"tk_ing_a\"\n";
        fs::write(&config, format!("server_url = \"{server}\"\n{token}{own}")).unwrap();

        let same = ["connect", "--no-service", "--all-repos"];
        let new = [&same[..], &["--url", &other, "--token", "tk_ing_b"]].concat();
        let named = [&same[..], &["--namespace", "core", "--json"]].concat();
        let steps: [(&[&str], &str, bool); 8] = [
            (&["init", "--allow-repo", "acme/api"], "local", false),
            (&["init", "--all-repos"], "local", false),
            (&same, "local", false),
            (&["init", "--namespace", "local"], "local", false),
            (&["init", "--namespace", "team"], "team", true),
            (&same, "team", false),
            (&new, "team", false),
            (&named, "core", true),
        ];
        for (args, namespace, is_told) in steps {
            let out = run(home.path(), args);
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {said}");
            let saved = fs::read_to_string(&config).unwrap();
            let line = format!("namespace = \"{namespace}\"\n");
            assert!(saved.contains(&line), "{args:?}: {saved}");
            assert_eq!(said.contains("a second time"), is_told, "{args:?}: {said}");
        }
    }

    #[test]
    fn a_team_never_gets_the_namespace_of_the_own_archive() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".config/tapekeep/config.toml");
        let said = |args: &[&str]| {
            let out = run(home.path(), args);
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "{said}");
            (said, fs::read_to_string(&config).unwrap())
        };
        let (_, new) = said(&["init", "--all-repos", "--namespace", "local"]);
        let own = format!(
            "server_url = \"{}\"\ntoken = \"tk_ing_a\"\n{new}",
            fake_server()
        );
        for command in [&["connect", "--no-service"][..], &["init", "--all-repos"]] {
            fs::write(&config, &own).unwrap();
            let team = fake_server();
            let (told, saved) = said(&[command, &["--url", &team, "--token", "tk_ing_b"]].concat());
            assert!(saved.contains("namespace = \"default\"\n"), "{saved}");
            assert!(!told.contains("a second time"), "{told}");
        }
    }

    #[test]
    fn a_namespace_before_the_first_server_needs_no_warning() {
        let home = tempfile::tempdir().unwrap();
        let out = run(home.path(), &["init", "--namespace", "team"]);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && said.is_empty(), "{said}");
        let out = connect(home.path(), &fake_server(), &["--token", "tk_ing_a"]);
        assert!(out.status.success());
        let saved = fs::read_to_string(home.path().join(".config/tapekeep/config.toml"));
        assert!(saved.unwrap().contains("namespace = \"team\"\n"));
    }
}
