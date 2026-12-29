#[cfg(test)]
#[cfg(unix)]
mod ports;

#[cfg(all(test, unix))]
mod up_ctrl_c {
    use std::fs;
    use std::io::{BufRead, BufReader};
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

    // why: the archive was gone and the open window went on, and nothing said so
    #[test]
    fn down_names_the_window_that_goes_on() {
        let home = tempfile::tempdir().unwrap();
        let daemon = home.path().join("tapekeepd");
        fs::write(&daemon, include_str!("fake_tapekeepd.py")).unwrap();
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
        let (port, _held) = super::ports::reserve();
        let tapekeep = |args: &[&str]| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_tapekeep"));
            command.args(args).env_clear();
            command.env("HOME", home.path()).env("USER", "tester");
            command.env("PATH", "/usr/bin:/bin");
            command
        };
        let mut up = tapekeep(&["up", "--port", &port.to_string(), "--tapekeepd"])
            .arg(&daemon)
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut shown = BufReader::new(up.stdout.take().unwrap()).lines();
        assert!(shown.any(|line| line.unwrap().contains("Ctrl+C")));

        let first = tapekeep(&["down"]).output().unwrap();
        signal(&["-INT", "--", &format!("-{}", up.id())]);
        up.wait().unwrap();
        let second = tapekeep(&["down"]).output().unwrap();

        let [first, second] = [first, second].map(|out| String::from_utf8(out.stdout).unwrap());
        assert!(first.contains("Stopped local tapekeepd"), "{first}");
        assert!(first.contains("still open in another window"), "{first}");
        assert!(!second.contains("another window"), "{second}");
    }

    #[test]
    fn ctrl_c_stops_the_watcher_and_leaves_the_server_running() {
        let home = tempfile::tempdir().unwrap();
        let daemon = home.path().join("tapekeepd");
        fs::write(&daemon, include_str!("fake_tapekeepd.py")).unwrap();
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
        let (port, _held) = super::ports::reserve();
        let port = port.to_string();
        let pid_file = home.path().join(format!("serving-{port}"));

        let mut up = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
            .args(["up", "--port", &port, "--tapekeepd"])
            .arg(&daemon)
            .env_clear()
            .env("HOME", home.path())
            .env("USER", "tester")
            .env("PATH", "/usr/bin:/bin")
            .stdout(Stdio::piped())
            .stderr(fs::File::create(home.path().join("said")).unwrap())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut shown = BufReader::new(up.stdout.take().unwrap()).lines();
        assert!(shown.any(|line| line.unwrap().contains("Ctrl+C")));

        assert!(signal(&["-INT", "--", &format!("-{}", up.id())]));
        assert!(up.wait().unwrap().success());
        let said = fs::read_to_string(home.path().join("said")).unwrap();
        assert!(said.contains("Run `tapekeep down` to stop it."), "{said}");

        let server = fs::read_to_string(&pid_file).unwrap();
        let still_running = signal(&["-0", server.trim()]);
        signal(&["-KILL", server.trim()]);
        assert!(still_running, "Ctrl+C reached the server too");
    }
}
