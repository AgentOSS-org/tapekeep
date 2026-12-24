use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

pub fn lines_with(file: &str, (from, to): (&str, &str), words: &[&str]) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(file);
    let code = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let start = code
        .find(from)
        .unwrap_or_else(|| panic!("{file} no longer contains `{from}`"));
    let end = code[start..]
        .find(to)
        .unwrap_or_else(|| panic!("{file} no longer contains `{to}`"));
    code[start..start + end]
        .lines()
        .map(str::trim)
        .filter(|line| words.iter().any(|w| line.contains(w)))
        .map(String::from)
        .collect()
}

// why: Loom ends the whole program when it finds a fault, so `#[should_panic]` cannot catch it
pub fn fails_with(name: &str, message: &str) {
    let program = env::current_exe().unwrap_or_else(|e| panic!("{e}"));
    let done = Command::new(program)
        .args([name, "--exact", "--ignored", "--nocapture"])
        .env("RUST_BACKTRACE", "0")
        .output()
        .unwrap_or_else(|e| panic!("{e}"));
    let said = String::from_utf8_lossy(&done.stderr);
    assert!(!done.status.success(), "{name} found no fault");
    assert!(said.contains(message), "{name} failed with:\n{said}");
}

// why: every order of the larger models takes minutes, so that is only for `LOOM_ALL_ORDERS=1`
pub fn switches(usual: usize) -> Option<usize> {
    env::var_os("LOOM_ALL_ORDERS").is_none().then_some(usual)
}
