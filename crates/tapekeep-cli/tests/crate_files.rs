#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Component, Path, PathBuf};

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|end| end == "rs") {
            found.push(path);
        }
    }
}

fn leaves(crate_dir: &Path, file: &Path, named: &str) -> bool {
    let mut depth = file
        .parent()
        .unwrap()
        .strip_prefix(crate_dir)
        .unwrap()
        .components()
        .count();
    for part in Path::new(named).components() {
        match part {
            Component::ParentDir if depth == 0 => return true,
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            _ => return true,
        }
    }
    false
}

fn included(text: &str) -> Vec<&str> {
    ["include_str!(", "include_bytes!(", "include!("]
        .iter()
        .flat_map(|name| text.split(name).skip(1))
        .filter_map(|rest| rest.trim_start().strip_prefix('"')?.split('"').next())
        .collect()
}

// why: a crate on crates.io holds only its own folder, so 1.0.3 of this one could not be built there
#[test]
fn no_crate_takes_in_a_file_from_outside_its_folder() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut outside = Vec::new();
    let mut seen = 0;
    for entry in fs::read_dir(crates).unwrap() {
        let crate_dir = entry.unwrap().path();
        if !crate_dir.join("Cargo.toml").is_file() || !crate_dir.join("src").is_dir() {
            continue;
        }
        let mut files = Vec::new();
        rust_files(&crate_dir.join("src"), &mut files);
        for file in files {
            let text = fs::read_to_string(&file).unwrap();
            for named in included(&text) {
                seen += 1;
                if leaves(&crate_dir, &file, named) {
                    outside.push(format!("{}: {named}", file.display()));
                }
            }
        }
    }
    assert!(seen >= 2, "the two built-in installers were not found");
    assert!(
        outside.is_empty(),
        "copy these into the crate:\n{}",
        outside.join("\n")
    );
}

#[test]
fn the_built_in_installers_are_the_published_ones() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let published = here.join("../../install");
    if !published.is_dir() {
        return;
    }
    for name in ["install.sh", "install.ps1"] {
        assert!(
            fs::read(here.join("install").join(name)).unwrap()
                == fs::read(published.join(name)).unwrap(),
            "copy install/{name} to crates/tapekeep-cli/install/{name}"
        );
    }
}
