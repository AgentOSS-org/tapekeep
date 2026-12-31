#![allow(clippy::unwrap_used)]

#[cfg(all(test, unix))]
#[path = "../../tapekeep-cli/tests/ports/mod.rs"]
mod ports;

#[cfg(all(test, unix))]
mod own_server {
    use std::fs;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tapekeep_schema::own_server::{ServerFile, lock};
    use tapekeep_server::seed_demo_archive;
    use tapekeep_store::{ArchiveStore, SqliteStore};

    fn tapekeepd(db: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tapekeepd"));
        command.arg("--db").arg(db).stdout(Stdio::null());
        command
    }

    fn wait_for<T>(mut found: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(found) = found() {
                return found;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn serve(db: &Path, listen: &str) -> (Child, ServerFile) {
        let child = tapekeepd(db).args(["serve", "--listen", listen]).spawn();
        let file = wait_for(|| ServerFile::read(db));
        (child.unwrap(), file)
    }

    fn end(mut server: Child, signal: &str) {
        let pid = server.id().to_string();
        Command::new("kill").args([signal, &pid]).status().unwrap();
        server.wait().unwrap();
    }

    async fn proof(address: &str, question: &str) -> Option<String> {
        let url = format!("http://{address}/healthz{question}");
        let health: serde_json::Value = reqwest::get(url).await.unwrap().json().await.unwrap();
        assert_eq!(health["ok"], true);
        health["proof"].as_str().map(Into::into)
    }

    #[tokio::test]
    async fn the_server_proves_itself_with_the_file_beside_its_archive() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("my archive.db");
        let path = dir.path().join("my archive.db.server");
        let (port, _held) = super::ports::reserve();
        let listen = format!("127.0.0.1:{port}");

        let (server, file) = serve(&db, &listen);
        assert_eq!(
            (file.pid, file.address.to_string()),
            (server.id(), listen.clone())
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let given = proof(&listen, "?nonce=abc").await.unwrap();
        assert!(file.is_proven_by(&given, "abc") && !file.is_proven_by(&given, "abd"));
        let too_long = format!("?nonce={}", "a".repeat(200));
        assert_eq!(proof(&listen, "").await, None);
        assert_eq!(proof(&listen, &too_long).await, None);

        let (other_port, _held_too) = super::ports::reserve();
        let second = tapekeepd(&db)
            .args(["serve", "--listen", &format!("127.0.0.1:{other_port}")])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&second.stderr);
        assert!(!second.status.success() && said.contains(&listen), "{said}");
        assert_eq!(ServerFile::read(&db).unwrap(), file);

        end(server, "-KILL");
        assert!(path.exists());
        let held = TcpListener::bind(&listen).unwrap();
        let stopped = tapekeepd(&db).args(["serve", "--listen", &listen]).output();
        assert!(!stopped.unwrap().status.success());
        assert!(!path.exists());
        drop(held);
        let child = tapekeepd(&db).args(["serve", "--listen", &listen]).spawn();
        let next = wait_for(|| ServerFile::read(&db).filter(|next| *next != file));
        let given = proof(&listen, "?nonce=abc").await.unwrap();
        assert!(next.is_proven_by(&given, "abc") && !file.is_proven_by(&given, "abc"));
        end(child.unwrap(), "-TERM");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn an_open_live_stream_does_not_keep_the_server_from_stopping() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("archive.db");
        let store: Arc<dyn ArchiveStore> = Arc::new(SqliteStore::open(&db).unwrap());
        let demo_pw = format!("demo-{}", tapekeep_schema::new_ulid());
        let token = seed_demo_archive(&store, "demo", &demo_pw).await.unwrap();
        drop(store);
        let (port, _held) = super::ports::reserve();
        let listen = format!("127.0.0.1:{port}");
        let (mut server, _) = serve(&db, &listen);
        let open = reqwest::Client::new().get(format!("http://{listen}/v1/stream"));
        let mut stream = open.bearer_auth(token).send().await.unwrap();
        assert_eq!(stream.status(), 200);
        assert!(stream.chunk().await.unwrap().is_some());
        let pid = server.id().to_string();
        Command::new("kill").args(["-TERM", &pid]).status().unwrap();
        let stopped = tokio::task::spawn_blocking(move || wait_for(|| server.try_wait().unwrap()));
        assert!(stopped.await.unwrap().success());
        while let Ok(Some(_)) = stream.chunk().await {}
    }

    #[test]
    fn a_server_opens_the_archive_only_with_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("archive.db");
        // why: opening this file fails, so the message tells which of the two came first
        fs::write(&db, "not a database").unwrap();
        let held = lock(&db).unwrap().unwrap();
        let serve = || {
            let made = tapekeepd(&db)
                .args(["serve", "--listen", "127.0.0.1:0"])
                .output()
                .unwrap();
            assert!(!made.status.success());
            String::from_utf8_lossy(&made.stderr).into_owned()
        };
        let said = serve();
        assert!(said.contains("already has a running server"), "{said}");
        drop(held);
        let said = serve();
        assert!(said.contains("not a database"), "{said}");
    }

    #[test]
    fn a_restore_waits_until_the_server_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("archive.db");
        let backup = dir.path().join("backup.db");
        let (port, _held) = super::ports::reserve();
        let (server, _) = serve(&db, &format!("127.0.0.1:{port}"));
        let run = |what: &str, file: &Path| tapekeepd(&db).arg(what).arg(file).output().unwrap();
        let made = run("backup", &backup);
        assert!(made.status.success(), "{made:?}");
        let safety_copies = || {
            let files = fs::read_dir(dir.path()).unwrap();
            files
                .filter(|f| {
                    let name = f.as_ref().unwrap().file_name();
                    name.to_string_lossy().contains(".pre-restore-")
                })
                .count()
        };

        let refused = run("restore", &backup);
        let said = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success(), "{said}");
        assert!(said.contains("already has a running server"), "{said}");
        assert_eq!(safety_copies(), 0);
        let onto_itself = run("backup", &db);
        let said = String::from_utf8_lossy(&onto_itself.stderr);
        assert!(!onto_itself.status.success(), "{said}");
        assert!(said.contains("would overwrite the archive"), "{said}");

        end(server, "-TERM");
        let restored = run("restore", &backup);
        assert!(restored.status.success(), "{restored:?}");
        assert_eq!(safety_copies(), 1);
    }

    #[tokio::test]
    async fn a_server_for_every_address_proves_only_the_one_it_was_asked_on() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("archive.db");
        let (port, _held) = super::ports::reserve();
        let (server, file) = serve(&db, &format!("0.0.0.0:{port}"));
        for (address, is_proof) in [("127.0.0.1", true), ("127.0.0.2", false)] {
            if cfg!(target_os = "linux") || is_proof {
                let given = proof(&format!("{address}:{port}"), "?nonce=n")
                    .await
                    .unwrap();
                assert_eq!(file.is_proven_by(&given, "n"), is_proof, "{address}");
            }
        }
        end(server, "-TERM");
    }
}
