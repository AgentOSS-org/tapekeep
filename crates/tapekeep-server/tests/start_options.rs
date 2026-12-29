#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};

const PASSWORD: &str = "correct-horse-9";

fn tapekeepd(db: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tapekeepd"));
    command
        .arg("--db")
        .arg(db)
        .env_clear()
        .env("TAPEKEEP_INIT_PASSWORD", PASSWORD)
        .env("TAPEKEEP_NEW_PASSWORD", PASSWORD);
    // why: Windows opens no network socket without SystemRoot
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
}

fn run(db: &Path, args: &str) -> (bool, String) {
    let out = tapekeepd(db).args(args.split(' ')).output().unwrap();
    let said = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    (out.status.success(), said)
}

#[test]
fn a_server_with_a_mistyped_proxy_does_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("a.db");
    for bad in ["localhost", "10.0.0.0/99", "127.0.0.1,nonsense"] {
        let args = format!("serve --listen 127.0.0.1:0 --trusted-proxies {bad}");
        let (started, said) = run(&db, &args);
        let named = bad.split(',').next_back().unwrap();
        assert!(!started && said.contains(&format!("'{named}'")), "{said}");
        assert!(!db.exists(), "it stops before it makes an archive");
    }
}

fn cookie_with(db: &Path, options: &[&str]) -> String {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap().to_string();
    drop(free);
    let mut server = tapekeepd(db)
        .args(["serve", "--listen", &address])
        .args(options)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(server.stderr.take().unwrap()).lines();
    let mut log = Vec::new();
    let started = said.any(|line| {
        let line = line.unwrap();
        let ready = line.contains("listening");
        log.push(line);
        ready
    });
    assert!(started, "tapekeepd did not start: {}", log.join("\n"));
    let form = format!("handle=ops&password={PASSWORD}");
    let mut stream = TcpStream::connect(&address).unwrap();
    write!(
        stream,
        "POST /login HTTP/1.1\r\nhost: {address}\r\nconnection: close\r\ncontent-type: application/x-www-form-urlencoded\r\ncontent-length: {}\r\n\r\n{form}",
        form.len()
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    server.kill().unwrap();
    server.wait().unwrap();
    let cookie = answer.lines().find(|l| l.starts_with("set-cookie:"));
    cookie
        .unwrap_or_else(|| panic!("no cookie: {answer}"))
        .into()
}

#[test]
fn an_https_address_makes_the_sign_in_cookie_secure() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("a.db");
    assert!(run(&db, "init --handle ops").0);
    for (options, is_secure) in [
        (&["--public-url", "https://x.example"][..], true),
        (&["--public-url", "http://x.example"], false),
        (&["--secure-cookies"], true),
        (&[], false),
    ] {
        let cookie = cookie_with(&db, options);
        assert_eq!(
            cookie.contains("; Secure"),
            is_secure,
            "{options:?}: {cookie}"
        );
    }
}

#[test]
fn help_never_shows_a_password_from_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    for command in ["init", "reset-password", "user add"] {
        let (worked, said) = run(&dir.path().join("a.db"), &format!("{command} --help"));
        assert!(worked && said.contains("--password"), "{said}");
        assert!(!said.contains(PASSWORD), "{command}: {said}");
        assert!(command != "user add" || said.contains("admin"), "{said}");
    }
}

#[test]
fn only_create_team_makes_a_new_team() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("a.db");
    assert!(run(&db, "init --handle ops").0);
    for command in ["token mint --handle al", "user add --handle al"] {
        let (worked, said) = run(&db, &format!("{command} --team enginering"));
        assert!(!worked && said.contains("only: engineering"), "{said}");
        assert!(said.contains("--create-team"), "{said}");
    }
    let (worked, said) = run(&db, "user disable --handle al --team enginering");
    assert!(!worked && said.contains("no team 'enginering'"), "{said}");
    for args in [
        "token mint --handle al",
        "token mint --handle al --team Engineering",
        "user add --handle bo",
        "user add --handle cy --team side --create-team",
        "token mint --handle cy --team side",
    ] {
        let (worked, said) = run(&db, args);
        assert!(worked, "{args}: {said}");
    }
}
