use std::io;
use std::path::Path;
use std::process::Command;

fn tapekeepd(db: &Path, args: &str) -> io::Result<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_tapekeepd"))
        .arg("--db")
        .arg(db)
        .args(args.split(' '))
        .env_clear()
        .env("TAPEKEEP_INIT_PASSWORD", "correct-horse-9")
        .env("TAPEKEEP_NEW_PASSWORD", "correct-horse-9")
        .output()?;
    assert!(out.status.success(), "{args}: {out:?}");
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn a_token_without_a_name_gets_the_owners() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("archive.db");
    tapekeepd(&db, "init --handle maria --team local").unwrap();
    tapekeepd(&db, "user add --handle al --role member --team local").unwrap();
    tapekeepd(&db, "user add --handle bo --role owner --team local").unwrap();
    tapekeepd(&db, "token mint --scope ingest --team local").unwrap();
    tapekeepd(&db, "token mint --handle al --scope read --team local").unwrap();
    let list = tapekeepd(&db, "token list").unwrap();
    let name_of = |scope: &str| {
        let line = list.lines().find(|line| line.contains(scope)).unwrap();
        line.split_whitespace().nth(1).unwrap().to_string()
    };
    assert_eq!(name_of("ingest"), "maria", "{list}");
    assert_eq!(name_of("read"), "al", "{list}");
}
