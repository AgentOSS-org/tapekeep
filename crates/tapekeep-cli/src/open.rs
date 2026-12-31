use std::io::{self, IsTerminal};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::outlive_ctrl_c;

const BROWSER_WAIT: Duration = Duration::from_secs(3);

fn is_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

pub(crate) fn is_person_there() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal() && !is_set("CI")
}

// why: without a screen in front of the person, a browser would open where nobody sees it
fn has_screen(is_set: impl Fn(&str) -> bool) -> bool {
    let any = |names: &[&str]| names.iter().any(|name| is_set(name));
    let has_display = cfg!(any(windows, target_os = "macos"));
    !any(&["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "CI"])
        && (has_display || any(&["DISPLAY", "WAYLAND_DISPLAY"]))
}

pub(crate) fn can_open_browser() -> bool {
    io::stdout().is_terminal() && has_screen(is_set)
}

pub(crate) fn show_in_browser(url: &str) -> bool {
    // why: Windows starts the browser through a shell, which must get nothing to interpret
    let is_plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '.' | '-');
    io::stdout().is_terminal()
        && has_screen(is_set)
        && url.starts_with("http://")
        && url.chars().all(is_plain)
        && start_browser(url).is_ok_and(has_opened)
}

fn start_browser(url: &str) -> io::Result<Child> {
    let (program, args): (_, &[&str]) = if cfg!(windows) {
        ("cmd", &["/C", "start", ""])
    } else if cfg!(target_os = "macos") {
        ("/usr/bin/open", &[])
    } else {
        ("xdg-open", &[])
    };
    let mut cmd = Command::new(program);
    outlive_ctrl_c(&mut cmd);
    cmd.args(args).arg(url);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

// why: `xdg-open` stays while a browser runs that it had to start itself
fn has_opened(mut child: Child) -> bool {
    let end = Instant::now() + BROWSER_WAIT;
    while Instant::now() < end {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_browser_opens_only_in_front_of_the_person() {
        let with = |set: &[&str]| has_screen(|name| set.contains(&name));
        assert!(with(&["DISPLAY"]) && with(&["WAYLAND_DISPLAY"]));
        assert_eq!(with(&[]), cfg!(any(windows, target_os = "macos")));
        for far in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "CI"] {
            assert!(!with(&["DISPLAY", far]), "{far}");
        }
    }
}
