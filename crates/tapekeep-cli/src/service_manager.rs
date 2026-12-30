use std::ffi::OsStr;
use std::io;
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::local_server::{INSTALL, UP};
use crate::onboarding::CliError;
use tapekeep_schema::E_SERVICE_UNAVAILABLE;

pub(crate) const GOES_ON: &str = "Your computer's service manager doesn't answer, so the Tapekeep services can't be stopped now. One that collects sessions goes on until you restart your computer.";
const ANSWER_LIMIT: Duration = Duration::from_secs(10);
const NOTICE: Duration = Duration::from_secs(2);
const LOOK_AGAIN: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Works,
    Refuses,
    Silent,
}

// why: after a crash of the desktop it can take every request and answer none, and one question finds that out for all
fn answer() -> Answer {
    static ANSWER: OnceLock<Answer> = OnceLock::new();
    *ANSWER.get_or_init(|| {
        let question: &[&str] = if cfg!(target_os = "macos") {
            &["list"]
        } else {
            &["show", "--property=Version"]
        };
        let mut command = command(question);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        match run(command) {
            Ok(out) if out.status.success() => Answer::Works,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Answer::Silent,
            _ => Answer::Refuses,
        }
    })
}

pub(crate) fn is_silent() -> bool {
    answer() == Answer::Silent
}

pub(crate) fn works() -> bool {
    !cfg!(windows) && answer() == Answer::Works
}

pub(crate) fn ask<S: AsRef<OsStr>>(args: &[S]) -> io::Result<Output> {
    if is_silent() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let mut command = command(args);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    run(command)
}

pub(crate) fn does(args: &[&str]) -> bool {
    ask(args).is_ok_and(|out| out.status.success())
}

fn command<S: AsRef<OsStr>>(args: &[S]) -> Command {
    let mut command = if cfg!(target_os = "macos") {
        Command::new("launchctl")
    } else {
        let mut systemctl = Command::new("systemctl");
        systemctl.arg("--user");
        systemctl
    };
    command.args(args).stdin(Stdio::null());
    command
}

fn run(mut command: Command) -> io::Result<Output> {
    let mut child = command.spawn()?;
    let began = Instant::now();
    let mut is_told = false;
    while child.try_wait()?.is_none() {
        if !is_told && began.elapsed() > NOTICE {
            eprintln!("Waiting for your computer's service manager.");
            is_told = true;
        }
        if began.elapsed() > ANSWER_LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(LOOK_AGAIN);
    }
    child.wait_with_output()
}

pub(crate) fn no_service(has_server: bool) -> CliError {
    let hint = if has_server {
        format!(
            "Run `{UP}` instead: it records in the background without that service. After the next restart of your computer, `{INSTALL}` works again."
        )
    } else {
        "Keep `tapekeep watch` open instead. After the next restart of your computer, `tapekeep service install --enable` works again.".into()
    };
    CliError::new(
        E_SERVICE_UNAVAILABLE,
        "your computer's service manager doesn't answer, so the Tapekeep services can't be started",
        hint,
    )
}
