#[cfg(unix)]
#[cfg(test)]
mod up_user_names {
    use std::fs;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    const DAEMON: &str = r#"#!/bin/sh
case "$3" in
init) handle=$5 ;;
token)
    [ "$5" = --handle ] || exit 0
    handle=$6 ;;
*) exit 1 ;;
esac
echo "$handle" >> "$HOME/handles"
if ! echo "$handle" | LC_ALL=C grep -Eqx '[a-z0-9._-]{2,32}'; then
    echo "error: invalid handle '$handle': must match [a-z0-9._-]{2,32}" >&2
    exit 1
fi
[ "$3" = init ] && : > "$2"
"#;

    fn up(home: &Path, variable: &str, name: &str, more: &[&str]) -> String {
        run(home, variable, name, &["up", "--once"], more)
    }

    fn run(home: &Path, variable: &str, name: &str, command: &[&str], more: &[&str]) -> String {
        let daemon = home.join("tapekeepd");
        fs::write(&daemon, DAEMON).unwrap();
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port().to_string();
        drop(free);
        let out = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
            .args(command)
            .args(["--port", &port, "--tapekeepd"])
            .arg(&daemon)
            .args(more)
            .env_clear()
            .env("HOME", home)
            .env(variable, name)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        String::from_utf8([out.stdout, out.stderr].concat()).unwrap()
    }

    #[test]
    fn every_user_name_gives_a_handle_that_works() {
        let long = "x".repeat(50);
        let cut = "x".repeat(32);
        let cut_at_a_space = format!("{} smith", "x".repeat(31));
        for (name, handle) in [
            ("tester", "tester"),
            ("Bob", "bob"),
            ("_svc-", "_svc-"),
            ("John Smith", "john-smith"),
            ("DOMAIN+user", "domain-user"),
            (r"DOMAIN\user", "domain-user"),
            ("José", "jose"),
            ("Jose\u{301} Garci\u{301}a", "jose-garcia"),
            ("Ünal", "unal"),
            ("Søren Weiß", "soren-weiss"),
            ("Ægir Þórðarson", "aegir-thordarson"),
            ("Łukasz Żak", "lukasz-zak"),
            ("Андрей", "local"),
            ("Анна", "local"),
            ("J", "local"),
            ("-v", "local"),
            ("", "local"),
            (&long, &cut),
            (&cut_at_a_space, &cut[1..]),
        ] {
            for variable in ["USER", "USERNAME"] {
                let home = tempfile::tempdir().unwrap();
                let first = up(home.path(), variable, name, &[]);
                assert!(
                    first.contains(&format!("handle   : {handle}\n"))
                        && first.contains(&format!("reset-password --handle {handle} ")),
                    "{name}: {first}"
                );
                let says_why = first.contains(&format!("so yours is \"{handle}\""));
                let differs = !name.is_empty() && !name.eq_ignore_ascii_case(handle);
                assert_eq!(says_why, differs, "{first}");
                let second = up(home.path(), variable, name, &[]);
                assert!(!second.contains("so yours is"), "{second}");
                let used = fs::read_to_string(home.path().join("handles")).unwrap();
                let used: Vec<_> = used.lines().collect();
                assert!(
                    used.len() >= 2 && used.iter().all(|h| *h == handle),
                    "{used:?}"
                );
            }
        }
    }

    #[test]
    fn the_printed_reset_command_works_in_a_folder_with_a_space() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("John Smith's & Söhne");
        fs::create_dir(&folder).unwrap();
        let output = up(&folder, "USER", "John Smith", &[]);
        let (_, command) = output.split_once("Reset anytime via: ").unwrap();
        let command = command.lines().next().unwrap().trim_end_matches(')');
        let daemon = "#!/bin/sh\nprintf '%s\\n' \"$@\"\n";
        fs::write(folder.join("tapekeepd"), daemon).unwrap();
        let typed = command.replace("<new>", "secret");
        let out = Command::new("sh").args(["-c", &typed]).output().unwrap();
        let archive = folder.join(".local/state/tapekeep/local-archive.db");
        let expected = format!(
            "--db\n{}\nreset-password\n--handle\njohn-smith\n--password\nsecret\n",
            archive.display()
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "{command}");
    }

    #[test]
    fn the_background_service_makes_the_same_handle() {
        let home = tempfile::tempdir().unwrap();
        let install = ["service", "install", "--with-local-daemon"];
        let output = run(home.path(), "USER", "John Smith", &install, &[]);
        assert!(output.contains("handle   : john-smith\n"), "{output}");
        assert!(output.contains("so yours is \"john-smith\""), "{output}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_service_that_systemd_refuses_gets_advice_that_helps() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("O'Brien");
        fs::create_dir(&folder).unwrap();
        let install = ["service", "install", "--with-local-daemon"];
        let output = run(&folder, "USER", "tester", &install, &[]);
        assert!(
            output.contains("Keep `tapekeep up` open instead"),
            "{output}"
        );
        assert!(!output.contains("systemctl"), "{output}");
    }

    #[test]
    fn a_handle_that_was_typed_is_not_changed() {
        let home = tempfile::tempdir().unwrap();
        let output = up(home.path(), "USER", "tester", &["--handle", "User 404"]);
        assert!(output.contains("invalid handle 'User 404'"), "{output}");
        assert!(output.contains("hint: Pass `--handle` with"), "{output}");
        assert!(!output.contains("password"), "{output}");
        assert!(!output.contains("URL"), "{output}");
    }
}
