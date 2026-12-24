use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::Utc;
use tapekeep_harnesses::{DiscoveredSource, DiscoveryReport, harness_display_name};
use tapekeep_redact::TraceIgnore;
use tapekeep_schema::HarnessKind;

use crate::collect::{ClosedFolder, PollSourceError};

const SOURCE: &str = "closed:";

#[derive(Debug, Default)]
struct Place {
    tools: BTreeSet<HarnessKind>,
    is_file: bool,
}

#[derive(Debug, Default)]
pub(crate) struct ClosedLogs(BTreeMap<PathBuf, Place>);

impl ClosedLogs {
    pub fn look_for_places(&mut self, report: &DiscoveryReport, ignore: &TraceIgnore) {
        self.0.retain(|_, place| place.is_file);
        for place in &report.closed {
            if !ignore.is_ignored(&place.path.to_string_lossy()) {
                self.add(place.path.clone(), place.harness, false);
            }
        }
    }

    pub fn look_for_files(&mut self, report: &DiscoveryReport, ignore: &TraceIgnore) {
        for src in &report.sources {
            if !ignore.is_ignored(&src.path.to_string_lossy()) {
                self.add_files_of(src);
            }
        }
    }

    pub fn add_files_of(&mut self, src: &DiscoveredSource) -> bool {
        let closed = src.closed_files();
        for file in &closed {
            self.add(file.clone(), src.harness, true);
        }
        !closed.is_empty()
    }

    fn add(&mut self, path: PathBuf, tool: HarnessKind, is_file: bool) {
        let place = self.0.entry(path).or_default();
        place.tools.insert(tool);
        place.is_file = is_file;
    }

    pub fn errors(&self) -> impl Iterator<Item = PollSourceError> {
        self.0.iter().map(|(path, place)| PollSourceError {
            source_id: format!("{SOURCE}{}", path.display()),
            harness: place.tools.first().map_or("", |t| t.as_str()).to_string(),
            path: path.display().to_string(),
            error: "Tapekeep may not open it".into(),
            occurred_at: Utc::now().to_rfc3339(),
        })
    }

    // why: `sudo` can leave a hundred closed logs behind, and one command opens them all
    pub fn by_command(&self, own_dir: &Path, home: &Path) -> Vec<ClosedFolder> {
        let mut in_folder = BTreeMap::<_, usize>::new();
        let remedies: Vec<_> = self
            .0
            .keys()
            .map(|path| Remedy::find(path, own_dir, home))
            .collect();
        for (path, remedy) in self.0.keys().zip(&remedies) {
            *in_folder.entry((path.parent(), remedy.kind())).or_default() += 1;
        }
        let mut groups = BTreeMap::<Remedy, Vec<(&PathBuf, &Place)>>::new();
        for ((path, place), remedy) in self.0.iter().zip(&remedies) {
            let is_alone = in_folder[&(path.parent(), remedy.kind())] == 1;
            let remedy = match path.parent() {
                Some(folder) if !is_alone => remedy.for_all_in(path, folder),
                _ => remedy.clone(),
            };
            groups.entry(remedy).or_default().push((path, place));
        }
        let mut all: Vec<_> = groups
            .into_iter()
            .map(|(remedy, places)| {
                let tools: BTreeSet<_> = places.iter().flat_map(|(_, p)| &p.tools).collect();
                let folder = match (&places[..], &remedy) {
                    ([(path, _)], _) => path,
                    (_, Remedy::Own(at) | Remedy::Allow(at) | Remedy::Unknown(at)) => at,
                };
                let files = places.iter().filter(|(_, p)| p.is_file).count();
                ClosedFolder {
                    folder: folder.display().to_string(),
                    chats: 0,
                    to_open: remedy.command(places.len() > 1),
                    tools: tools
                        .into_iter()
                        .map(|t| harness_display_name(*t).into())
                        .collect(),
                    files,
                    folders: places.len() - files,
                }
            })
            .collect();
        all.sort_by_key(|f| std::cmp::Reverse(f.folders + f.files));
        all
    }
}

pub(crate) fn without_places(errors: &mut Vec<PollSourceError>, closed: &mut Vec<ClosedFolder>) {
    errors.retain(|e| !e.source_id.starts_with(SOURCE));
    closed.retain(|c| !c.is_place_of_logs());
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Remedy {
    Own(PathBuf),
    Allow(PathBuf),
    Unknown(PathBuf),
}

impl Remedy {
    fn kind(&self) -> u8 {
        match self {
            Self::Own(_) => 0,
            Self::Allow(_) => 1,
            Self::Unknown(_) => 2,
        }
    }

    fn for_all_in(&self, path: &Path, folder: &Path) -> Self {
        match self {
            Self::Own(at) if at != path => self.clone(),
            Self::Own(_) => Self::Own(folder.into()),
            Self::Allow(_) => Self::Allow(folder.into()),
            Self::Unknown(_) => Self::Unknown(folder.into()),
        }
    }

    // why: only what lies in the home folder is surely meant to be the user's own
    #[cfg(unix)]
    fn find(path: &Path, own_dir: &Path, home: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;
        let look = |p: &Path| std::fs::symlink_metadata(p).ok();
        // why: before the first import Tapekeep has no folder of its own to compare with
        let owner = |p: &Path| std::fs::metadata(p).ok().map(|m| m.uid());
        let me = owner(own_dir).or_else(|| owner(home));
        let is_foreign = |p: &Path| {
            p.starts_with(home)
                && p != home
                && me.is_some()
                && look(p).is_some_and(|m| Some(m.uid()) != me)
        };
        let Some(meta) = look(path).filter(|m| !m.is_symlink()) else {
            return Self::Unknown(path.into());
        };
        let needed = if meta.is_dir() { 0o500 } else { 0o400 };
        if Some(meta.uid()) == me && meta.mode() & needed != needed {
            return Self::Allow(path.into());
        }
        let foreign = path.ancestors().take(2).find(|p| is_foreign(p));
        match foreign {
            Some(first) => {
                let topmost = first.ancestors().take_while(|p| is_foreign(p)).last();
                Self::Own(topmost.unwrap_or(first).into())
            }
            None => Self::Unknown(path.into()),
        }
    }

    #[cfg(not(unix))]
    fn find(path: &Path, _own_dir: &Path, _home: &Path) -> Self {
        Self::Unknown(path.into())
    }

    fn command(&self, for_many: bool) -> Option<String> {
        let (Self::Own(at) | Self::Allow(at) | Self::Unknown(at)) = self;
        let folder = at.display().to_string();
        if folder.chars().any(|c| c.is_control() || c == '\'') {
            return None;
        }
        match self {
            Self::Own(_) => Some(format!("sudo chown -R \"$(id -u)\" '{folder}'")),
            Self::Allow(_) if for_many => Some(format!("chmod -R u+rX '{folder}'")),
            Self::Allow(at) if at.is_dir() => Some(format!("chmod u+rx '{folder}'")),
            Self::Allow(_) => Some(format!("chmod u+r '{folder}'")),
            Self::Unknown(_) => None,
        }
    }
}

pub(crate) fn describe_place(closed: &ClosedFolder, shown: &str) -> [String; 2] {
    let tools = closed.tools.join(", ");
    let many = |n: usize, what: &str| {
        (n > 0).then(|| format!("{n} {what}{}", if n == 1 { "" } else { "s" }))
    };
    let said = match (closed.folders, closed.files) {
        (1, 0) => format!(
            "NOT complete: Tapekeep may not open {shown}, so it can't see whether chats of {tools} are in there"
        ),
        (0, 1) => format!(
            "NOT complete: Tapekeep may not open {shown}, so what {tools} wrote in there is not saved"
        ),
        (folders, files) => {
            let parts: Vec<_> = many(folders, "folder")
                .into_iter()
                .chain(many(files, "file"))
                .collect();
            format!(
                "NOT complete: Tapekeep may not open {} of {tools} in {shown}, so the chats in them are not saved",
                parts.join(" and ")
            )
        }
    };
    let help = match &closed.to_open {
        Some(command) => format!("  to save them: {command}"),
        None => "  your user can't open it, so those chats stay out until it can".into(),
    };
    [said, help]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn many_closed_logs_get_one_command_and_a_name_with_a_quote_gets_none() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let mut closed = ClosedLogs::default();
        let mut close = |path: &str, tool, is_file| {
            let path = home.join(path);
            fs::create_dir_all(if is_file {
                path.parent().unwrap()
            } else {
                &path
            })
            .unwrap();
            if is_file {
                fs::write(&path, "").unwrap();
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            closed.add(path, tool, is_file);
        };
        for name in [
            "a/1.jsonl",
            "a/2.jsonl",
            "a/3.jsonl",
            "b/4.jsonl",
            "it's/5.jsonl",
        ] {
            close(name, HarnessKind::ClaudeCode, true);
        }
        close("shared", HarnessKind::Cursor, false);
        close("shared", HarnessKind::Copilot, false);
        let said: Vec<_> = closed
            .by_command(home, home)
            .iter()
            .flat_map(|c| describe_place(c, &c.folder))
            .collect();
        let has =
            |text: String| assert!(said.iter().any(|l| l.contains(&text)), "{text}: {said:#?}");
        let at = home.display();
        has(format!("may not open 3 files of Claude Code in {at}/a, so"));
        has(format!("chmod -R u+rX '{at}/a'"));
        has(format!(
            "may not open {at}/b/4.jsonl, so what Claude Code wrote"
        ));
        has(format!("chmod u+r '{at}/b/4.jsonl'"));
        has(format!(
            "may not open {at}/shared, so it can't see whether chats of"
        ));
        has(format!("chmod u+rx '{at}/shared'"));
        has("your user can't open it".into());
        assert_eq!((said.len(), closed.errors().count()), (8, 6));
    }

    #[test]
    fn what_belongs_to_root_gets_chown_but_only_inside_the_home_folder() {
        let own = tempfile::tempdir().unwrap();
        if fs::metadata(own.path()).unwrap().uid() == 0 {
            return;
        }
        let command = |home: &str| {
            let remedy = Remedy::find(Path::new("/etc/passwd"), own.path(), Path::new(home));
            remedy.command(false)
        };
        assert_eq!(command("/").unwrap(), "sudo chown -R \"$(id -u)\" '/etc'");
        assert_eq!(command("/home"), None);
    }
}
