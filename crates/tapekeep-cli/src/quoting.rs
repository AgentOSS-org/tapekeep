use std::path::Path;

pub(crate) const NEW_PASSWORD: &str = "<new>";

fn is_plain(word: &str, for_windows: bool) -> bool {
    let is_safe = |c: char| {
        c.is_alphanumeric() || "/._-:@+=,".contains(c) || (for_windows && matches!(c, '\\' | '~'))
    };
    !word.is_empty() && word.chars().all(is_safe)
}

pub(crate) fn command(words: &[&str]) -> String {
    command_for(cfg!(windows), words)
}

fn command_for(windows: bool, words: &[&str]) -> String {
    let is_shown_as_is = |word: &str| word == NEW_PASSWORD || is_plain(word, windows);
    if words.iter().all(|word| is_shown_as_is(word)) {
        return words.join(" ");
    }
    if !windows {
        let quoted = words.iter().map(|word| match is_shown_as_is(word) {
            true => (*word).to_string(),
            false => format!("'{}'", word.replace('\'', r"'\''")),
        });
        return quoted.collect::<Vec<_>>().join(" ");
    }
    // why: PowerShell needs `&` before a quoted program and cmd refuses it, but both can run this
    let quoted = words.iter().map(|word| {
        if is_plain(word, windows) {
            return (*word).to_string();
        }
        let mut inside = String::new();
        for c in word.chars() {
            inside.push(c);
            // why: PowerShell ends a quoted word at a curly quote too
            if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
                inside.push(c);
            }
        }
        format!("'{inside}'")
    });
    format!(
        "powershell -c \"& {}\"",
        quoted.collect::<Vec<_>>().join(" ")
    )
}

pub(crate) fn systemd_word(path: &Path) -> String {
    let word = path.display().to_string();
    if is_plain(&word, false) {
        return word;
    }
    let escaped = word
        .replace('\\', r"\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{escaped}\"")
}

// why: systemd replaces `$$` only in the words after the program
pub(crate) fn systemd_program(path: &Path) -> String {
    systemd_word(path).replace("$$", "$")
}

pub(crate) fn systemd_refuses(program: &Path) -> bool {
    program.to_string_lossy().contains(['\'', '"', '\\'])
}

pub(crate) fn plist_string(path: &Path) -> String {
    let text = path.display().to_string();
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!("<string>{escaped}</string>")
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use proptest::prelude::*;

    use super::*;

    const ODD: [&str; 7] = [
        "/data/John Smith/a.db",
        "/data/O'Brien/a.db",
        "/data/R&D; echo no/a.db",
        "/data/$HOME `id` $(id)/a.db",
        "/data/a\"b\\c/a.db",
        "/data/José/a.db",
        "/data/*/a.db",
    ];

    #[cfg(unix)]
    #[test]
    fn sh_reads_every_path_as_one_word() {
        for path in ODD {
            let line = command_for(false, &["printf", "[%s]", path, "--db", path]);
            let out = std::process::Command::new("sh")
                .args(["-c", &line])
                .output();
            let read = String::from_utf8(out.unwrap().stdout).unwrap();
            assert_eq!(read, format!("[{path}][--db][{path}]"), "{line}");
        }
    }

    #[cfg(unix)]
    fn word() -> impl Strategy<Value = String> {
        let word = prop_oneof![
            "[^\\x00]{0,20}",
            "[ '\"\\\\$`!*?~#&;|<>(){}\\[\\]\n\t=%^a-c-]{0,12}",
        ];
        word.prop_filter("a password to fill in stays as it is", |w| {
            w != NEW_PASSWORD
        })
    }

    #[cfg(unix)]
    proptest! {
        #[test]
        fn sh_reads_a_quoted_command_as_the_same_words(
            words in prop::collection::vec(word(), 1..8),
        ) {
            let mut all = vec!["printf", r"%s\0"];
            all.extend(words.iter().map(String::as_str));
            let line = command_for(false, &all);
            let out = std::process::Command::new("sh").args(["-c", &line]).output()?;
            let read = String::from_utf8(out.stdout)?;
            let read: Vec<&str> = read.split_terminator('\0').collect();
            prop_assert_eq!(read, words, "{}", line);
        }
    }

    #[test]
    fn a_command_with_plain_paths_has_no_quotes() {
        let words = ["/opt/tapekeepd", "--db", "/data/José/a.db", NEW_PASSWORD];
        assert_eq!(command_for(false, &words), words.join(" "));
        let words = [
            r"C:\bin\tapekeepd.exe",
            "--db",
            r"C:\JOHNSM~1\a.db",
            NEW_PASSWORD,
        ];
        assert_eq!(command_for(true, &words), words.join(" "));
    }

    #[test]
    fn windows_gets_one_line_for_both_of_its_shells() {
        let program = r"D:\John O'Brien’s\tapekeepd.exe";
        assert_eq!(
            command_for(true, &[program, "--password", NEW_PASSWORD]),
            r#"powershell -c "& 'D:\John O''Brien’’s\tapekeepd.exe' --password '<new>'""#
        );
    }

    #[test]
    fn service_files_keep_a_path_in_one_piece() {
        let word = |path: &str| systemd_word(Path::new(path));
        assert_eq!(word("/data/ann/a.db"), "/data/ann/a.db");
        assert_eq!(word("/data/John Smith/a.db"), "\"/data/John Smith/a.db\"");
        assert_eq!(word(r#"/a"b\c %h $d"#), r#""/a\"b\\c %%h $$d""#);
        let program = systemd_program(Path::new("/$d/tapekeepd"));
        assert_eq!(program, "\"/$d/tapekeepd\"");
        assert!(systemd_refuses(Path::new("/data/O'Brien/tapekeepd")));
        assert!(!systemd_refuses(Path::new("/data/R&D 100% $x/tapekeepd")));
        let text = plist_string(Path::new("/data/R&D <x>/a b"));
        assert_eq!(text, "<string>/data/R&amp;D &lt;x&gt;/a b</string>");
    }
}
