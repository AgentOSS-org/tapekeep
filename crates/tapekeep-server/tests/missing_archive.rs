use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Output};

fn tapekeepd(db: &Path, args: &[&str]) -> io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_tapekeepd"))
        .arg("--db")
        .arg(db)
        .args(args)
        .env_clear()
        .env("TAPEKEEP_INIT_PASSWORD", "correct-horse-9")
        .output()
}

#[test]
fn a_mistyped_path_is_reported_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy.db");
    let copy = copy.to_str().unwrap();
    let commands: [&[&str]; 8] = [
        &["doctor"],
        &["check"],
        &["compact"],
        &["backup", copy],
        &["user", "disable", "--handle", "al"],
        &[
            "user",
            "add",
            "--handle",
            "al",
            "--password",
            "correct-horse-9",
        ],
        &["token", "mint", "--handle", "al", "--scope", "read"],
        &[
            "reset-password",
            "--handle",
            "al",
            "--password",
            "correct-horse-9",
        ],
    ];
    let missing = dir.path().join("typo.db");
    let empty = dir.path().join("cut-short.db");
    fs::write(&empty, "").unwrap();
    for db in [&missing, &empty] {
        for args in commands {
            let out = tapekeepd(db, args).unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{args:?}");
            assert!(said.contains("there is no archive at"), "{args:?}: {said}");
            assert!(said.contains(db.to_str().unwrap()), "{args:?}: {said}");
        }
    }
    assert!(!missing.exists());
    assert_eq!(fs::metadata(&empty).unwrap().len(), 0);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

    let db = dir.path().join("new.db");
    for args in [
        &["init", "--handle", "ops", "--team", "core"][..],
        &["doctor"],
    ] {
        let out = tapekeepd(&db, args).unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {said}");
    }
}
