#[cfg(test)]
#[cfg(unix)]
mod uninstall_ownership {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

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
            fs::copy(env!("CARGO_BIN_EXE_tapekeep"), &bin).unwrap();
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
