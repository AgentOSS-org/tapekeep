#[cfg(test)]
#[cfg(unix)]
mod uninstall_ownership {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::time::{Duration, Instant};

    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    struct Home(TempDir);

    impl Home {
        fn new() -> Self {
            let dir = tempfile::Builder::new().prefix("John Smith ").tempdir();
            let home = Self(dir.unwrap());
            for tool in ["systemctl", "launchctl"] {
                let stub = home.write(
                    &format!("stubs/{tool}"),
                    "#!/bin/sh\necho \"$0 $*\" >> \"$HOME/service-calls\"\n",
                );
                fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
            }
            home
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.path().canonicalize().unwrap().join(rel)
        }

        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let path = self.path(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn unit(&self) -> &'static str {
            if cfg!(target_os = "macos") {
                "Library/LaunchAgents/org.agentoss.tapekeep.watch.plist"
            } else {
                ".config/systemd/user/tapekeep-watch.service"
            }
        }

        fn install(&self) -> PathBuf {
            let bin = self.path(".local/bin/tapekeep");
            fs::create_dir_all(bin.parent().unwrap()).unwrap();
            // why: if this test held the copy open for writing, a program started beside it would too, and "text file busy" stops the start
            let copied = Command::new("cp")
                .arg(env!("CARGO_BIN_EXE_tapekeep"))
                .arg(&bin)
                .status();
            assert!(copied.unwrap().success());
            let daemon = self.write(".local/bin/tapekeepd", "daemon");
            let line = |p: &Path, name: &str| {
                let sha = Sha256::digest(fs::read(p).unwrap());
                let hex: String = sha.iter().map(|b| format!("{b:02x}")).collect();
                format!("{hex}  {name}\n")
            };
            let receipt = format!(
                "# tapekeep-receipt v1 v0.1.0\n{}{}",
                line(&bin, "tapekeep"),
                line(&daemon, "tapekeepd")
            );
            self.write(".local/bin/.tapekeep-receipt", &receipt);
            let run = bin.display();
            let service = if cfg!(target_os = "macos") {
                format!("<string>org.agentoss.tapekeep.watch</string><string>{run}</string>\n")
            } else {
                format!("Description=Tapekeep Collector\nExecStart=\"{run}\" watch\n")
            };
            self.write(self.unit(), &service);
            self.write(
                ".config/tapekeep/config.toml",
                "client_id = \"cli_abc123\"\n",
            );
            self.write(
                ".local/state/tapekeep/redact-placeholder.key",
                &"a1".repeat(32),
            );
            self.write(".local/state/tapekeep/client.db-wal", "x");
            self.write(".local/state/tapekeep/spool/1.zst", "x");
            bin
        }

        fn uninstall(&self, exe: &Path, args: &[&str]) -> Output {
            Command::new(exe)
                .arg("uninstall")
                .args(args)
                .env_clear()
                .env("HOME", self.path(""))
                .env("PATH", self.path("stubs"))
                .output()
                .unwrap()
        }
    }

    #[test]
    fn keeps_everything_it_cannot_prove_it_created() {
        let home = Home::new();
        let foreign = [
            home.write(".local/bin/tapekeep", "other"),
            home.write(".local/bin/tapekeepd", "other"),
            home.write(home.unit(), "Description=Other\nExecStart=/opt/other\n"),
            home.write(".config/tapekeep/notes.txt", "other"),
            home.write(".local/state/tapekeep/tapekeepd.pid", "1"),
            home.write(".config/fish/completions/tapekeep.fish", "other"),
        ];
        let exe = Path::new(env!("CARGO_BIN_EXE_tapekeep"));
        let out = home.uninstall(exe, &["--purge-data"]);
        assert!(!out.status.success());
        for path in foreign {
            assert!(path.is_file(), "{} was removed", path.display());
        }
        assert!(!home.path("service-calls").exists());
    }

    #[test]
    fn linked_shell_profile_is_preserved() {
        let home = Home::new();
        let bin = home.install();
        let text = format!(
            "export PATH=\"{}:$PATH\" # added by the Tapekeep installer\n",
            bin.parent().unwrap().display()
        );
        let target = home.write("dotfiles/profile", &text);
        std::os::unix::fs::symlink(&target, home.path(".bashrc")).unwrap();
        let out = home.uninstall(&bin, &[]);
        assert!(!out.status.success());
        assert_eq!(fs::read_to_string(&target).unwrap(), text);
        assert!(home.path(".bashrc").is_symlink());
    }

    #[test]
    fn takes_out_only_the_path_line_of_the_installer() {
        let home = Home::new();
        let bin = home.install();
        let dir = bin.parent().unwrap().display();
        let mark = "# added by the Tapekeep installer";
        let ours = format!("export PATH=\"{dir}:$PATH\" {mark}\n");
        let own = format!(
            "alias a=b\nexport PATH=\"{dir}:$PATH\"\nexport PATH=\"/data/other:$PATH\" {mark}\n"
        );
        let bashrc = home.write(".bashrc", &format!("{own}{ours}echo end"));
        let zshrc = home.write(".zshrc", &own);
        let dry = home.uninstall(&bin, &["--dry-run"]);
        assert!(String::from_utf8_lossy(&dry.stdout).contains("the PATH line in"));
        assert!(fs::read_to_string(&bashrc).unwrap().contains(&ours));
        assert!(home.uninstall(&bin, &[]).status.success());
        assert_eq!(
            fs::read_to_string(&bashrc).unwrap(),
            format!("{own}echo end")
        );
        assert_eq!(fs::read_to_string(&zshrc).unwrap(), own);
        assert_eq!(
            fs::read_dir(home.path(""))
                .unwrap()
                .filter(|f| {
                    let name = f.as_ref().unwrap().file_name();
                    name.to_string_lossy().contains("before-tapekeep")
                })
                .count(),
            0
        );
    }

    #[test]
    fn removes_its_own_install_and_data() {
        let home = Home::new();
        let bin = home.install();
        let dry = home.uninstall(&bin, &["--purge-data", "--dry-run"]);
        assert!(dry.status.success() && bin.is_file());
        let out = home.uninstall(&bin, &["--purge-data"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for gone in [
            ".local/bin/tapekeep",
            ".local/bin/tapekeepd",
            ".local/bin/.tapekeep-receipt",
            home.unit(),
            ".config/tapekeep",
            ".local/state/tapekeep",
        ] {
            assert!(!home.path(gone).exists(), "{gone} is still there");
        }
        assert!(home.path("service-calls").is_file());
    }

    #[test]
    fn stops_what_records_in_the_background_first() {
        let home = Home::new();
        let bin = home.install();
        let tapekeep = |args: &[&str]| {
            let mut command = Command::new(&bin);
            command.args(args).env_clear();
            command.env("HOME", home.path(""));
            command.env("PATH", home.path("stubs"));
            command
        };
        fs::remove_file(home.path(".config/tapekeep/config.toml")).unwrap();
        let made = tapekeep(&["init", "--all-repos"]).output().unwrap();
        assert!(made.status.success(), "{made:?}");
        let mut watcher = tapekeep(&["watch", "--interval-secs", "1"])
            .env("TAPEKEEP_STARTED_BY", "up")
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = home.path(".local/state/tapekeep/watcher.pid");
        let end = Instant::now() + Duration::from_secs(30);
        while !pid.exists() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        let dry = home.uninstall(&bin, &["--dry-run"]);
        assert!(dry.status.success() && watcher.try_wait().unwrap().is_none());
        // why: `uninstall` waits for the process, and only this test can clear it away
        let waits = std::thread::spawn(move || watcher.wait().unwrap());
        let out = home.uninstall(&bin, &["--purge-data"]);
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{out:?}");
        assert!(
            said.contains("Stopped recording in the background"),
            "{said}"
        );
        assert!(waits.join().unwrap().success());
        assert!(!bin.exists() && !home.path(".local/state/tapekeep").exists());
    }

    #[test]
    fn takes_its_mcp_entries_out_of_the_clients_configs() {
        let home = Home::new();
        let bin = home.install();
        let claude = home.write(".claude.json", "{\"theme\": \"dark\"}");
        for client in ["claude-code", "codex"] {
            let out = Command::new(&bin)
                .args(["mcp", "config", "--client", client, "--write"])
                .env_clear()
                .env("HOME", home.path(""))
                .env("CODEX_HOME", home.path("moved codex"))
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        let codex = home.path("moved codex/config.toml");
        let written = fs::read_to_string(&claude).unwrap();
        assert!(written.contains("mcpServers") && codex.is_file());

        // why: CODEX_HOME is no longer set here, so only the saved path leads to that file
        let dry = home.uninstall(&bin, &["--purge-data", "--dry-run"]);
        let said = String::from_utf8_lossy(&dry.stdout).into_owned();
        for path in [&claude, &codex] {
            let line = format!("in {}", path.display());
            assert!(said.contains(&line), "{line}: {said}");
        }
        assert_eq!(fs::read_to_string(&claude).unwrap(), written);

        let out = home.uninstall(&bin, &["--purge-data"]);
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{out:?}");
        assert!(said.contains(".claude.json.before-tapekeep.bak"), "{said}");
        let left = fs::read_to_string(&claude).unwrap();
        assert!(left.contains("dark") && !left.contains("mcpServers"));
        assert!(!codex.exists());
        assert!(!home.path(".local/state/tapekeep").exists());
    }

    #[test]
    fn purge_names_what_could_not_be_deleted_and_can_be_repeated() {
        let home = Home::new();
        let bin = home.install();
        let spool = home.path(".local/state/tapekeep/spool");
        let lock = |mode| fs::set_permissions(&spool, fs::Permissions::from_mode(mode)).unwrap();
        lock(0o555);
        if fs::write(spool.join("root-may-write"), "").is_ok() {
            return;
        }
        let out = home.uninstall(&bin, &["--purge-data"]);
        lock(0o755);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(said.contains("1.zst could not be deleted"), "{said}");
        assert!(!said.contains("did not create"), "{said}");
        assert!(!said.contains("could not prove"), "{said}");
        let bin = home.install();
        let out = home.uninstall(&bin, &["--purge-data"]);
        assert!(out.status.success());
        assert!(!home.path(".local/state/tapekeep").exists());
    }

    #[test]
    fn purge_leaves_files_it_did_not_create_and_keeps_a_changed_binary() {
        let home = Home::new();
        let bin = home.install();
        let changed = home.write(".local/bin/tapekeepd", "changed since");
        let notes = home.write(".config/tapekeep/notes.txt", "mine");
        let out = home.uninstall(&bin, &["--purge-data"]);
        assert!(!out.status.success());
        assert!(notes.is_file() && changed.is_file() && !bin.exists());
        assert!(!home.path(".config/tapekeep/config.toml").exists());
        assert!(!home.path(".local/state/tapekeep").exists());
    }
}
