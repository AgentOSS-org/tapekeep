#![allow(clippy::unwrap_used)]

#[cfg(all(test, unix))]
mod up_upgrade {
    use std::fs;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    const NOTICE: &str = "Upgrading the archive: first a backup copy (2.5 GB)";

    fn up_with_an_upgrade(home: &Path, seconds: u32, failure: &str) -> Output {
        let daemon: PathBuf = home.join("tapekeepd");
        fs::write(&daemon, include_str!("fake_tapekeepd.py")).unwrap();
        fs::write(
            home.join("upgrade"),
            format!("{NOTICE}\n{seconds}\n{failure}"),
        )
        .unwrap();
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        drop(listener);
        let out = Command::new(env!("CARGO_BIN_EXE_tapekeep"))
            .args(["up", "--once", "--port", &port, "--tapekeepd"])
            .arg(&daemon)
            .env_clear()
            .env("HOME", home)
            .env("USER", "tester")
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let _ = fs::remove_file(home.join(format!("serving-{port}")));
        out
    }

    #[test]
    fn up_shows_the_upgrade_and_waits_for_it() {
        let home = tempfile::tempdir().unwrap();
        let out = up_with_an_upgrade(home.path(), 7, "");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{said}");
        assert_eq!(said.matches(NOTICE).count(), 1, "{said}");
        assert!(said.contains("The archive is upgraded."), "{said}");
    }

    #[test]
    fn up_reports_an_upgrade_that_failed() {
        let home = tempfile::tempdir().unwrap();
        let out = up_with_an_upgrade(home.path(), 0, "Error: disk trouble");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{said}");
        assert!(said.contains("disk trouble"), "{said}");
    }
}
