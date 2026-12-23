#[cfg(all(test, unix))]
mod up_ctrl_c {
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    fn signal(args: &[&str]) -> bool {
        Command::new("kill")
            .args(args)
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn ctrl_c_stops_the_watcher_and_leaves_the_server_running() {
        let home = tempfile::tempdir().unwrap();
        let daemon = home.path().join("tapekeepd");
        fs::write(&daemon, include_str!("fake_tapekeepd.py")).unwrap();
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        drop(listener);
        let pid_file = home.path().join(format!("serving-{port}"));

        let mut up = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
            .args(["up", "--port", &port, "--tapekeepd"])
            .arg(&daemon)
            .env_clear()
            .env("HOME", home.path())
            .env("USER", "tester")
            .env("PATH", "/usr/bin:/bin")
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut shown = BufReader::new(up.stdout.take().unwrap()).lines();
        assert!(shown.any(|line| line.unwrap().contains("Ctrl+C")));

        assert!(signal(&["-INT", "--", &format!("-{}", up.id())]));
        assert!(up.wait().unwrap().success());

        let server = fs::read_to_string(&pid_file).unwrap();
        let still_running = signal(&["-0", server.trim()]);
        signal(&["-KILL", server.trim()]);
        assert!(still_running, "Ctrl+C reached the server too");
    }
}
