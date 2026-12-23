#[cfg(unix)]
#[cfg(test)]
mod up_shows_the_sign_in {
    use std::fs;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    fn up(home: &Path, init: &str) -> (bool, String) {
        let daemon = home.join("tapekeepd");
        let set = home.join("password-set");
        fs::write(
            &daemon,
            format!(
                "#!/bin/sh\ncase \"$3\" in\ninit) printf %s \"$TAPEKEEP_INIT_PASSWORD\" > '{}'; {init};;\n*) exit 1;;\nesac\n",
                set.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let out = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
            .args(["up", "--once", "--tapekeepd"])
            .arg(&daemon)
            .args(["--port", &port.to_string()])
            .env_clear()
            .env("HOME", home)
            .env("USER", "tester")
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(!out.status.success());
        let shown = String::from_utf8_lossy(&out.stdout).into_owned();
        let password = fs::read_to_string(&set).unwrap();
        let is_shown = shown.contains(&password) && shown.contains("tester");
        (is_shown, shown + &String::from_utf8_lossy(&out.stderr))
    }

    #[test]
    fn a_failed_first_run_still_shows_the_password_it_set() {
        let home = tempfile::tempdir().unwrap();
        let (is_shown, output) = up(home.path(), ": > \"$2\"");
        assert!(is_shown, "stdout was: {output}");
    }

    #[test]
    fn a_first_run_on_a_full_disk_leaves_nothing_and_shows_no_password() {
        let home = tempfile::tempdir().unwrap();
        let archive = home.path().join(".local/state/tapekeep/local-archive.db");
        let cut_short = ": > \"$2\"; : > \"$2-shm\"; echo content > \"$2-wal\"";
        let no_room = ": > \"$2\"; echo 'database or disk is full' >&2; exit 1";
        for init in [cut_short, no_room] {
            let (is_shown, output) = up(home.path(), init);
            assert!(!is_shown && !archive.exists(), "{output}");
            for part in ["the disk is full", "1 MB", "run `tapekeep up` again"] {
                assert!(output.contains(part), "{output}");
            }
            assert!(!output.contains("doctor"), "{output}");
            let left = fs::read_dir(archive.parent().unwrap()).unwrap();
            let left: Vec<_> = left.flatten().map(|f| f.file_name()).collect();
            let starts_new = |f: &std::ffi::OsString| f.to_string_lossy().contains(".new-");
            assert!(!left.iter().any(starts_new), "{left:?}");
        }
        let (is_shown, output) = up(home.path(), ": > \"$2\"");
        assert!(is_shown && archive.exists(), "{output}");
    }

    #[test]
    fn a_first_run_killed_during_setup_is_started_again() {
        let home = tempfile::tempdir().unwrap();
        let archive = home.path().join(".local/state/tapekeep/local-archive.db");
        let (is_shown, _) = up(home.path(), ": > \"$2\"; kill -9 $PPID");
        assert!(!is_shown && !archive.exists());
        let (is_shown, output) = up(home.path(), ": > \"$2\"");
        assert!(is_shown, "stdout was: {output}");
        assert!(archive.exists());
        let left = fs::read_dir(archive.parent().unwrap()).unwrap();
        assert!(
            !left
                .flatten()
                .any(|f| f.file_name().to_string_lossy().contains(".new-"))
        );
    }
}
