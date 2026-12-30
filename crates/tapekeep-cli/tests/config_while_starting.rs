#[cfg(test)]
#[cfg(unix)]
mod ports;

#[cfg(unix)]
#[cfg(test)]
mod config_while_starting {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const LIMIT: Duration = Duration::from_secs(30);

    struct Running {
        program: Child,
        home: PathBuf,
    }

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.program.kill();
            let _ = self.program.wait();
            let _ = tapekeep(&self.home, &["down"]).output();
            for file in fs::read_dir(&self.home).unwrap().flatten() {
                // why: the stand-in for tapekeepd ends when its file is gone
                if file.file_name().to_string_lossy().starts_with("serving-") {
                    let _ = fs::remove_file(file.path());
                }
            }
        }
    }

    impl Running {
        fn start(home: &Path, args: &[&str]) -> Self {
            let file = |name: &str| fs::File::create(home.join(name)).unwrap();
            let program = tapekeep(home, args)
                .args(["--interval-secs", "1"])
                .stdout(file("out.txt"))
                .stderr(file("said.txt"))
                .spawn()
                .unwrap();
            let home = home.to_path_buf();
            Self { program, home }
        }

        fn said(&self) -> String {
            let read = |name: &str| fs::read_to_string(self.home.join(name)).unwrap();
            read("out.txt") + &read("said.txt")
        }

        fn ends_well(&mut self) -> bool {
            let end = Instant::now() + LIMIT;
            loop {
                match self.program.try_wait().unwrap() {
                    Some(done) => return done.success(),
                    None if Instant::now() > end => return false,
                    None => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        }

        fn says(&mut self, text: &str) -> bool {
            let end = Instant::now() + LIMIT;
            while !self.said().contains(text) {
                if Instant::now() > end || self.program.try_wait().unwrap().is_some() {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            true
        }
    }

    fn tapekeep(home: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tapekeep"));
        command
            .args(args)
            .current_dir(home)
            .env_clear()
            .env("HOME", home)
            .env("PATH", format!("{}:/usr/bin:/bin", home.display()))
            .stdin(Stdio::null());
        command
    }

    fn new_home() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        // why: a real service manager would start services for the person who runs the tests
        for name in ["systemctl", "launchctl"] {
            let stub = home.path().join(name);
            fs::write(&stub, "#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let made = tapekeep(home.path(), &["init", "--all-repos"]).output();
        assert!(made.unwrap().status.success());
        home
    }

    fn with_up(home: &Path, check: impl FnOnce(&[&str])) {
        let real = home.join("fake_tapekeepd.py");
        fs::write(&real, include_str!("fake_tapekeepd.py")).unwrap();
        let daemon = home.join("tapekeepd");
        let script = "#!/bin/sh\n[ -p before-the-archive ] && cat before-the-archive\nexec python3 fake_tapekeepd.py \"$@\"\n";
        fs::write(&daemon, script).unwrap();
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
        let (port, _held) = super::ports::reserve();
        let port = port.to_string();
        check(&[
            "up",
            "--tapekeepd",
            daemon.to_str().unwrap(),
            "--port",
            &port,
        ]);
    }

    // why: the program stops at the pipe until the folder is added, so the order is always the same
    fn reads_a_folder_added_at(home: &Path, pipe: &str, args: &[&str]) {
        let pipe = home.join(pipe);
        let made = Command::new("mkfifo").arg(&pipe).status().unwrap();
        assert!(made.success());
        let mut running = Running::start(home, args);
        let (send, opened) = mpsc::channel();
        let writer = pipe.clone();
        std::thread::spawn(move || send.send(fs::File::options().write(true).open(writer)));
        let gate = opened.recv_timeout(LIMIT);
        let gate = gate
            .unwrap_or_else(|e| panic!("{e}: {}", running.said()))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        for folder in [["claude-code", "work"], ["aider", "project"]] {
            let mut add = tapekeep(home, &["harnesses", "add"]);
            assert!(add.args(folder).output().unwrap().status.success());
        }
        fs::remove_file(&pipe).unwrap();
        drop(gate);

        if args[0] == "up" {
            assert!(running.ends_well(), "{}", running.said());
            assert!(running.said().contains("Recording: in the background"));
        } else {
            let is_read = running.says("(1 custom harness dir(s), 1 workspace root(s))");
            assert!(is_read, "{}", running.said());
        }
        let config = fs::read_to_string(home.join(".config/tapekeep/config.toml")).unwrap();
        for folder in ["work", "project"] {
            let folder = home.join(folder);
            assert!(config.contains(folder.to_str().unwrap()), "{config}");
        }
    }

    #[test]
    fn watch_reads_it() {
        let home = new_home();
        reads_a_folder_added_at(home.path(), ".config/tapekeep/traceignore", &["watch"]);
    }

    #[test]
    fn up_keeps_it_during_the_first_import() {
        let home = new_home();
        with_up(home.path(), |up| {
            reads_a_folder_added_at(home.path(), ".config/tapekeep/traceignore", up);
        });
    }

    #[test]
    fn up_keeps_it_while_it_creates_the_archive() {
        let home = new_home();
        with_up(home.path(), |up| {
            reads_a_folder_added_at(home.path(), "before-the-archive", up);
        });
    }

    #[test]
    fn a_start_without_a_change_reloads_nothing() {
        let home = new_home();
        let home = home.path();
        let mut watch = Running::start(home, &["watch"]);
        std::thread::sleep(Duration::from_secs(4));
        assert!(watch.program.try_wait().unwrap().is_none());
        assert!(!watch.said().contains("reloaded"), "{}", watch.said());
        drop(watch);
        with_up(home, |up| {
            let mut up = Running::start(home, up);
            assert!(up.ends_well(), "{}", up.said());
            std::thread::sleep(Duration::from_secs(4));
            let state = home.join(".local/state/tapekeep");
            assert!(state.join("watcher.pid").exists());
            let log = fs::read_to_string(state.join("watcher.log")).unwrap();
            assert!(!log.contains("reloaded"), "{log}");
        });
    }

    #[test]
    fn programs_that_save_at_the_same_time_keep_each_others_changes() {
        let home = new_home();
        let home = home.path();
        let folders: Vec<_> = (0..12).map(|n| format!("work{n:02}")).collect();
        let mut commands: Vec<_> = folders
            .iter()
            .map(|folder| vec!["harnesses", "add", "claude-code", folder])
            .collect();
        commands.push(vec!["amp", "off"]);
        commands.push(vec!["feedback", "enable"]);
        let start = |args: &Vec<&str>| {
            let mut program = tapekeep(home, args);
            program.stdout(Stdio::null()).spawn().unwrap()
        };
        let running: Vec<_> = commands.iter().map(start).collect();
        for mut program in running {
            assert!(program.wait().unwrap().success());
        }
        let config = fs::read_to_string(home.join(".config/tapekeep/config.toml")).unwrap();
        for folder in &folders {
            assert!(config.contains(folder), "{folder} is lost: {config}");
        }
        for answer in ["amp_chats = false", "feedback_enabled = true"] {
            assert!(config.contains(answer), "{answer} is lost: {config}");
        }
    }
}
