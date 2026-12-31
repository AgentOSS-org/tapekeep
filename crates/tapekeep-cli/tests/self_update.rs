#[cfg(test)]
#[cfg(target_os = "linux")]
mod ports;

#[cfg(test)]
#[cfg(target_os = "linux")]
mod self_update {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::net::UdpSocket;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output};
    use std::time::{Duration, Instant};

    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    const DAEMON: &str = include_str!("fake_tapekeepd.py");
    const INSTALL_SH: &str = include_str!("../install/install.sh");
    const OLD: &str = "v1.0.0-rc.1";
    const NEW: &str = "v1.0.0-rc.2";
    const NEXT: &str = "v1.0.0";
    const LAST_CHECK: &str = ".local/state/tapekeep/last-update-check";

    const CURL: &str = r#"#!/bin/sh
if [ -e "$HOME/server-hangs" ]; then
  echo $$ > "$HOME/hanging"
  exec sleep 900
fi
url=
while [ "$#" -gt 0 ]; do
  case "$1" in
    -D|--proto|--connect-timeout|--speed-limit|--speed-time) shift 2 ;;
    -o)
      out="$2"
      echo "$url" >> "$HOME/asked"
      cp "$HOME/served/${url#https://get.tapekeep.dev/}" "$out"
      url=
      shift 2
      ;;
    https://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
"#;

    const SYSTEMCTL: &str = include_str!("fake_systemctl.sh");

    fn sha(path: &Path) -> String {
        hex::encode(Sha256::digest(fs::read(path).unwrap()))
    }

    fn run(command: &mut Command) {
        let out = command.output().unwrap();
        assert!(out.status.success(), "{command:?}: {}", text(&out));
    }

    fn text(out: &Output) -> String {
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    }

    fn executable(path: &Path, content: &[u8]) {
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // why: on a busy test machine an update can take a minute, and a long limit costs nothing when it is quick
    fn soon(mut is_so: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(180);
        while !is_so() {
            if Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    struct Home {
        dir: TempDir,
        port: u16,
        _held: UdpSocket,
    }

    impl Home {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (port, held) = super::ports::reserve();
            let home = Self {
                dir,
                port,
                _held: held,
            };
            for folder in ["stub", "bin", "served", ".config/tapekeep/test-installers"] {
                fs::create_dir_all(home.path(folder)).unwrap();
            }
            executable(&home.path("stub/curl"), CURL.as_bytes());
            executable(&home.path("stub/systemctl"), SYSTEMCTL.as_bytes());
            run(Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"])
                .arg(home.path("key")));
            let key = fs::read_to_string(home.path("key.pub")).unwrap();
            let (before, rest) = INSTALL_SH.split_once("ALLOWED_SIGNERS_CONTENT='").unwrap();
            let (_, after) = rest.split_once('\'').unwrap();
            let key: Vec<&str> = key.split(' ').take(2).collect();
            let signer = format!(
                "release@agentoss.org namespaces=\"agentoss-release\" {}",
                key.join(" ")
            );
            let script = format!("{before}ALLOWED_SIGNERS_CONTENT='{signer}'{after}");
            fs::write(
                home.path(".config/tapekeep/test-installers/install.sh"),
                script,
            )
            .unwrap();
            home.release(OLD, DAEMON);
            home.latest(OLD);
            run(&mut home.installer());
            home
        }

        fn installer(&self) -> Command {
            let mut command = Command::new("sh");
            command
                .arg(self.path(".config/tapekeep/test-installers/install.sh"))
                .arg("--bin-dir")
                .arg(self.path("bin"))
                .arg("--no-run-demo")
                .env_clear()
                .env("HOME", self.dir.path())
                .env("PATH", self.search_path());
            command
        }

        fn service(&self) -> Child {
            let log = fs::File::create(self.path("service.log")).unwrap();
            self.tapekeep(&["watch", "--interval-secs", "1"])
                .env("TAPEKEEP_STARTED_BY", "service")
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap()
        }

        fn a_day_passes(&self) {
            let _ = fs::remove_file(self.path(LAST_CHECK));
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }

        fn search_path(&self) -> String {
            format!("{}:/usr/bin:/bin", self.path("stub").display())
        }

        fn archive(version: &str) -> String {
            let target = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
            format!("{version}/tapekeep-{target}.tar.gz")
        }

        fn sign(&self, path: &Path) {
            let mut signature = path.as_os_str().to_os_string();
            signature.push(".sig");
            let _ = fs::remove_file(signature);
            run(Command::new("ssh-keygen")
                .args(["-q", "-Y", "sign", "-n", "agentoss-release", "-f"])
                .arg(self.path("key"))
                .arg(path));
        }

        fn release(&self, version: &str, daemon: &str) {
            let folder = self.path(&format!("made-{version}"));
            fs::create_dir(&folder).unwrap();
            let program = folder.join("tapekeep");
            let stripped = Command::new("strip")
                .args([env!("CARGO_BIN_EXE_tapekeep"), "-o"])
                .arg(&program)
                .status();
            if !stripped.is_ok_and(|done| done.success()) {
                fs::copy(env!("CARGO_BIN_EXE_tapekeep"), &program).unwrap();
            }
            let mut end = OpenOptions::new().append(true).open(&program).unwrap();
            end.write_all(version.as_bytes()).unwrap();
            drop(end);
            executable(
                &folder.join("tapekeepd"),
                format!("{daemon}\n# {version}\n").as_bytes(),
            );
            fs::create_dir_all(self.path(&format!("served/{version}"))).unwrap();
            let archive = self.path("served").join(Self::archive(version));
            run(Command::new("tar")
                .args(["-I", "gzip -1", "-cf"])
                .arg(&archive)
                .arg("-C")
                .arg(&folder)
                .args(["tapekeep", "tapekeepd"]));
            let sums = archive.with_file_name("SHA256SUMS");
            let name = archive.file_name().unwrap().to_str().unwrap();
            fs::write(&sums, format!("{}  {name}\n", sha(&archive))).unwrap();
            self.sign(&sums);
        }

        fn latest(&self, version: &str) {
            let archive = Self::archive(version);
            let list = self.path("served/releases.json");
            let content = serde_json::json!({
                "latest": version,
                "releases": [{ "version": version, "artifacts": [
                    { "path": archive, "sha256": sha(&self.path("served").join(&archive)) },
                ]}],
            });
            fs::write(&list, serde_json::to_string_pretty(&content).unwrap()).unwrap();
            self.sign(&list);
        }

        fn new_release(&self) {
            self.release(NEW, DAEMON);
            self.latest(NEW);
        }

        fn tapekeep(&self, args: &[&str]) -> Command {
            let mut command = Command::new(self.path("bin/tapekeep"));
            command
                .args(args)
                .env_clear()
                .env("HOME", self.dir.path())
                .env("USER", "tester")
                .env("PATH", self.search_path());
            command
        }

        fn run(&self, args: &[&str]) -> Output {
            self.tapekeep(args).output().unwrap()
        }

        fn ok(&self, args: &[&str]) -> String {
            let out = self.run(args);
            assert!(out.status.success(), "{args:?}: {}", text(&out));
            text(&out)
        }

        fn up(&self, more: &[&str]) {
            let port = self.port.to_string();
            let mut args = vec!["up", "--port", &port];
            args.extend(more);
            self.ok(&args);
        }

        fn no_services(&self) {
            executable(&self.path("stub/systemctl"), b"#!/bin/sh\nexit 1\n");
        }

        fn watcher(&self) -> Option<String> {
            let file = self.path(".local/state/tapekeep/watcher.pid");
            Some(fs::read_to_string(file).ok()?.lines().next()?.to_string())
        }

        fn records_with(&self, version: &str) -> bool {
            let made = sha(&self.path(&format!("made-{version}/tapekeep")));
            let program = |pid| fs::read(format!("/proc/{pid}/exe")).ok();
            self.watcher()
                .and_then(program)
                .is_some_and(|bytes| hex::encode(Sha256::digest(bytes)) == made)
        }

        fn has(&self, version: &str) -> bool {
            ["tapekeep", "tapekeepd"].iter().all(|name| {
                sha(&self.path("bin").join(name))
                    == sha(&self.path(&format!("made-{version}")).join(name))
            })
        }

        fn server(&self) -> Option<String> {
            fs::read_to_string(self.path(&format!("serving-{}", self.port))).ok()
        }

        fn runs(&self, version: &str) -> bool {
            let url = format!("http://127.0.0.1:{}/healthz?nonce=1", self.port);
            let health = Command::new("/usr/bin/curl").args(["-s", &url]).output();
            let sha = sha(&self.path(&format!("made-{version}/tapekeepd")));
            String::from_utf8_lossy(&health.unwrap().stdout).contains(&sha)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let service = fs::read_to_string(self.path("watch.pid")).ok();
            for pid in service.into_iter().chain(self.watcher()) {
                let _ = Command::new("kill").arg(pid.trim()).output();
            }
            let _ = fs::remove_file(self.path(&format!("serving-{}", self.port)));
        }
    }

    #[test]
    fn an_update_installs_the_new_version_and_restarts_the_server() {
        for more in [&["--once"][..], &[]] {
            let home = Home::new();
            home.up(more);
            assert!(home.ok(&["update"]).contains("you have it"));
            home.new_release();
            let before = home.server();
            let notes = format!(
                "What's new: https://github.com/AgentOSS-org/tapekeep/releases/tag/{NEW}\n"
            );
            assert!(home.ok(&["update", "--check"]).contains(&notes));
            assert!(home.has(OLD) && home.runs(OLD) && home.server() == before);

            let said = home.ok(&["update"]);
            assert!(
                said.contains("runs again") && said.contains(&notes),
                "{said}"
            );
            assert!(home.has(NEW) && home.runs(NEW), "{said}");
            let after = home.server();
            assert_ne!(after, before);
            assert!(home.ok(&["update"]).contains("you have it"));
            assert_eq!(home.server(), after);
        }
    }

    #[test]
    fn an_update_goes_on_recording_without_services() {
        let home = Home::new();
        home.no_services();
        home.up(&[]);
        let before = home.watcher().unwrap();
        assert!(home.records_with(OLD));
        home.release(NEW, DAEMON);
        home.latest(NEW);
        let archive = home.path("served").join(Home::archive(NEW));
        let good = fs::read(&archive).unwrap();
        fs::write(&archive, "damaged").unwrap();
        let out = home.run(&["update"]);
        assert!(!out.status.success(), "{}", text(&out));
        assert!(home.has(OLD) && home.records_with(OLD), "{}", text(&out));

        fs::write(&archive, good).unwrap();
        let out = home.run(&["update", "--json"]);
        assert!(out.status.success(), "{}", text(&out));
        let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["watcher_restarted"], true, "{answer}");
        assert_eq!(answer["server_restarted"], true, "{answer}");
        assert!(home.has(NEW) && home.runs(NEW) && home.records_with(NEW));
        assert_ne!(home.watcher().unwrap(), before);

        home.ok(&["down"]);
        home.release(NEXT, DAEMON);
        home.latest(NEXT);
        let answer = home.run(&["update", "--json"]);
        let answer: serde_json::Value = serde_json::from_slice(&answer.stdout).unwrap();
        assert_eq!(answer["watcher_restarted"], false, "{answer}");
        assert!(home.has(NEXT) && home.watcher().is_none());
    }

    #[test]
    fn a_recorder_without_services_updates_itself_when_asked_to() {
        let home = Home::new();
        home.no_services();
        home.up(&["--interval-secs", "1"]);
        let before = home.watcher().unwrap();
        home.new_release();
        let said = home.ok(&["update", "--auto", "on"]);
        assert!(!said.contains("nothing happens until"), "{said}");
        assert!(soon(|| home.has(NEW) && home.records_with(NEW)));
        assert_eq!(home.watcher().unwrap(), before);
        assert!(home.ok(&["down"]).contains("Stopped recording"));
    }

    #[test]
    fn a_background_service_that_1_0_2_set_up_is_restarted_and_its_watcher_is_named() {
        let home = Home::new();
        home.up(&[]);
        assert!(!home.ok(&["update"]).contains("older Tapekeep"));
        for (unit, old) in [
            ("tapekeepd.service", "Environment=TAPEKEEPD_SERVICE=1\n"),
            ("tapekeep-watch.service", ""),
        ] {
            let unit = home.path(".config/systemd/user").join(unit);
            let now = fs::read_to_string(&unit).unwrap();
            let before = now.replace("Environment=TAPEKEEP_STARTED_BY=service\n", old);
            assert_ne!(before, now);
            fs::write(&unit, before).unwrap();
        }
        run(Command::new(home.path("stub/systemctl"))
            .args(["--user", "restart", "tapekeepd.service"])
            .env_clear()
            .env("HOME", home.dir.path())
            .env("PATH", home.search_path()));
        assert!(soon(|| home.runs(OLD)));

        home.new_release();
        let said = home.ok(&["update"]);
        assert!(said.contains("runs again") && home.runs(NEW), "{said}");
        assert!(said.contains("older Tapekeep"), "{said}");
        let said = home.ok(&["update", "--auto", "on"]);
        assert!(said.contains("older Tapekeep"), "{said}");
    }

    #[test]
    fn an_uninstall_after_an_update_leaves_nothing_even_if_tapekeep_never_ran() {
        let home = Home::new();
        home.new_release();
        home.ok(&["update"]);
        assert!(home.path(".local/state/tapekeep/last-update").exists());
        let mut uninstall = home.installer();
        let out = uninstall.args(["--uninstall", "--purge-data"]).output();
        let said = text(&out.unwrap());
        assert!(!home.path(".local/state/tapekeep").exists(), "{said}");
    }

    #[test]
    fn a_service_manager_that_never_answers_does_not_hold_up_an_update() {
        let home = Home::new();
        home.up(&[]);
        home.new_release();
        executable(&home.path("stub/systemctl"), b"#!/bin/sh\nexec sleep 900\n");
        let began = Instant::now();
        let out = home.run(&["update"]);
        assert!(!out.status.success() && began.elapsed() < Duration::from_secs(600));
        assert!(
            text(&out).contains("service manager doesn't answer"),
            "{}",
            text(&out)
        );
        assert!(home.has(NEW) && home.runs(OLD));
        executable(&home.path("stub/systemctl"), SYSTEMCTL.as_bytes());
        assert!(home.ok(&["update"]).contains("runs again") && home.runs(NEW));
    }

    #[test]
    fn nothing_changes_for_an_older_list_or_a_wrong_signature() {
        let home = Home::new();
        home.new_release();
        home.ok(&["update"]);
        home.latest(OLD);
        assert!(home.ok(&["update"]).contains("older"));
        assert!(home.has(NEW));

        let home = Home::new();
        home.new_release();
        let list = home.path("served/releases.json");
        let forged = fs::read_to_string(&list).unwrap().replace(NEW, "v9.0.0");
        fs::write(&list, forged).unwrap();
        for args in [&["update", "--check"][..], &["update"]] {
            let out = home.run(args);
            assert!(!out.status.success(), "{}", text(&out));
            assert!(
                text(&out).contains("releases.json is wrong"),
                "{}",
                text(&out)
            );
            assert!(home.has(OLD));
        }
    }

    #[test]
    fn an_old_release_does_not_pass_for_the_new_version() {
        let home = Home::new();
        home.new_release();
        let served = |rel: &str| home.path("served").join(rel);
        fs::copy(served(&Home::archive(OLD)), served(&Home::archive(NEW))).unwrap();
        for name in ["SHA256SUMS", "SHA256SUMS.sig"] {
            fs::copy(
                served(&format!("{OLD}/{name}")),
                served(&format!("{NEW}/{name}")),
            )
            .unwrap();
        }
        let out = home.run(&["update"]);
        assert!(!out.status.success());
        assert!(text(&out).contains("lists another"), "{}", text(&out));
        assert!(text(&out).contains("unchanged"), "{}", text(&out));
        assert!(home.has(OLD));
    }

    #[test]
    fn an_update_that_was_stopped_in_between_is_finished_by_the_next_one() {
        let home = Home::new();
        home.up(&["--once"]);
        home.new_release();
        let receipt = home.path("bin/.tapekeep-receipt");
        let old = fs::read_to_string(&receipt).unwrap();
        let mut unfinished = old.replace(OLD, NEW);
        for name in ["tapekeepd", "tapekeep"] {
            let digest = sha(&home.path(&format!("made-{NEW}/{name}")));
            unfinished.push_str(&format!("{digest}  {name}\n"));
        }
        fs::write(&receipt, unfinished).unwrap();
        fs::copy(
            home.path(&format!("made-{NEW}/tapekeepd")),
            home.path("bin/next"),
        )
        .unwrap();
        fs::rename(home.path("bin/next"), home.path("bin/tapekeepd")).unwrap();

        assert!(home.ok(&["update", "--check"]).contains("is available"));
        home.ok(&["stats", "--help"]);
        home.ok(&["update"]);
        assert!(home.has(NEW) && home.runs(NEW));
        assert!(home.ok(&["update"]).contains("you have it"));
    }

    #[test]
    fn a_program_that_our_installer_did_not_put_there_stays() {
        let home = Home::new();
        home.new_release();
        fs::remove_file(home.path("asked")).unwrap();
        let mut program = OpenOptions::new()
            .append(true)
            .open(home.path("bin/tapekeep"))
            .unwrap();
        program.write_all(b"changed").unwrap();
        drop(program);
        let out = home.run(&["update"]);
        assert!(!out.status.success());
        assert!(text(&out).contains("not put here by its installer"));
        assert!(!home.path("asked").exists());
    }

    #[test]
    fn a_new_server_that_does_not_start_comes_with_the_way_back() {
        let home = Home::new();
        home.up(&["--once"]);
        home.release(NEW, "#!/bin/sh\necho 'Error: disk trouble' >&2; exit 1\n");
        home.latest(NEW);
        let copy = home.path(".local/state/tapekeep/local-archive.db.pre-v9.bak");
        let old_copy = copy.with_extension("old.bak");
        fs::write(&old_copy, "").unwrap();
        let out = home.run(&["update"]);
        let said = text(&out);
        assert!(!out.status.success(), "{said}");
        let bin = home.path("bin");
        let back = format!("--version {OLD} --bin-dir {}\n", bin.display());
        for part in ["disk trouble", "tapekeep down", &back] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert!(!said.contains("restore"), "{said}");
    }

    #[test]
    fn the_background_service_updates_itself_only_when_asked_to() {
        let home = Home::new();
        home.up(&["--once"]);
        home.new_release();
        fs::remove_file(home.path("asked")).unwrap();
        let mut watch = home.service();
        std::thread::sleep(Duration::from_secs(3));
        assert!(!home.path("asked").exists());
        assert!(watch.try_wait().unwrap().is_none());

        home.ok(&["update", "--auto", "on"]);
        assert_eq!(watch.wait().unwrap().code(), Some(75));
        assert!(home.has(NEW) && home.runs(OLD));
        assert!(home.ok(&["update"]).contains("runs again"));
        assert!(home.runs(NEW));

        fs::remove_file(home.path("asked")).unwrap();
        let mut watch = home.service();
        std::thread::sleep(Duration::from_secs(3));
        assert!(!home.path("asked").exists());
        watch.kill().unwrap();
        watch.wait().unwrap();
        home.ok(&["update", "--auto", "off"]);
    }

    #[test]
    fn new_chats_arrive_while_the_download_server_hangs() {
        let home = Home::new();
        home.up(&["--once"]);
        home.new_release();
        home.ok(&["update", "--auto", "on"]);
        fs::write(home.path("server-hangs"), "").unwrap();
        let mut watch = home.service();
        assert!(soon(|| home.path("hanging").exists()));
        assert!(!home.path("got-chats").exists());

        let id = "aaaaaaaa-1111-4111-8111-000000000001";
        let chat = home.path(&format!(".claude/projects/-home-dev/{id}.jsonl"));
        fs::create_dir_all(chat.parent().unwrap()).unwrap();
        let line = serde_json::json!({
            "type": "user", "uuid": "1", "sessionId": id, "cwd": "/home/dev",
            "timestamp": "2026-12-22T10:00:00Z", "message": { "role": "user", "content": "hello" },
        });
        fs::write(&chat, format!("{line}\n")).unwrap();
        assert!(soon(|| home.path("got-chats").exists()));

        let pid = fs::read_to_string(home.path("hanging")).unwrap();
        let hanging = PathBuf::from(format!("/proc/{}", pid.trim()));
        assert!(hanging.exists() && home.has(OLD));
        run(Command::new("kill").arg(watch.id().to_string()));
        assert!(watch.wait().unwrap().success());
        assert!(soon(|| !hanging.exists()));
    }

    #[test]
    fn automatic_updates_leave_out_the_version_somebody_went_back_from() {
        let home = Home::new();
        home.new_release();
        home.ok(&["update"]);
        let go_back = || run(home.installer().args(["--version", OLD]));
        go_back();
        assert!(home.ok(&["update"]).contains(NEW) && home.has(NEW));
        go_back();
        home.ok(&["update", "--auto", "on"]);
        let mut watch = home.service();
        let log = || fs::read_to_string(home.path("service.log")).unwrap();
        assert!(soon(|| log().contains("you went back")));
        for listed in [NEW, OLD, NEW] {
            home.latest(listed);
            fs::remove_file(home.path("asked")).unwrap();
            home.a_day_passes();
            assert!(soon(|| home.path("asked").exists()));
            std::thread::sleep(Duration::from_secs(2));
        }
        assert_eq!(log().matches("you went back").count(), 1, "{}", log());
        assert!(home.has(OLD) && watch.try_wait().unwrap().is_none());
        assert!(home.ok(&["update", "--check"]).contains("you went back"));

        home.release(NEXT, DAEMON);
        home.latest(NEXT);
        home.a_day_passes();
        assert_eq!(watch.wait().unwrap().code(), Some(75));
        assert!(home.has(NEXT));
    }

    #[test]
    fn a_server_that_a_killed_update_stopped_runs_again_after_the_next_one() {
        for is_wanted in [true, false] {
            let home = Home::new();
            fs::write(home.path("stubborn"), "").unwrap();
            home.up(&["--once"]);
            home.new_release();
            let mut update = home.tapekeep(&["update"]).spawn().unwrap();
            let note = home.path(".local/state/tapekeep/update.lock");
            assert!(soon(|| fs::read(&note).is_ok_and(|n| !n.is_empty())));
            update.kill().unwrap();
            update.wait().unwrap();
            run(Command::new("kill").args(["-KILL", &home.server().unwrap()]));
            fs::remove_file(home.path("stubborn")).unwrap();
            fs::remove_file(home.path(&format!("serving-{}", home.port))).unwrap();
            if !is_wanted {
                home.ok(&["down"]);
            }
            let said = home.ok(&["update"]);
            assert_eq!(said.contains("runs again"), is_wanted, "{said}");
            assert_eq!(home.server().is_some(), is_wanted, "{said}");
            assert!(home.has(NEW));
        }
    }

    #[test]
    fn a_fresh_install_takes_no_old_release_for_the_new_one() {
        let home = Home::new();
        home.new_release();
        let served = |rel: &str| home.path("served").join(rel);
        fs::copy(served(&Home::archive(OLD)), served(&Home::archive(NEW))).unwrap();
        for name in ["SHA256SUMS", "SHA256SUMS.sig"] {
            let (old, new) = (format!("{OLD}/{name}"), format!("{NEW}/{name}"));
            fs::copy(served(&old), served(&new)).unwrap();
        }
        let out = home.installer().output().unwrap();
        assert!(!out.status.success());
        assert!(text(&out).contains("lists another"), "{}", text(&out));
        assert!(home.has(OLD));
    }
}
