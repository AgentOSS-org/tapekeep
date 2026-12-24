use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapekeep_spool::SourceCheckpoint;

use crate::collect_files_with_ext;
use crate::parsers::{codex_texts, codex_typed_texts, parse_timestamp};
use crate::safe_fs::{NO_FOLDER, UNCLEAR_FOLDER, open_regular_path};

const MAX_FIRST_LINE: u64 = 1024 * 1024;

// why: up to 0.31 Codex wrote each item without a wrapper and without a time, and only the first line has an id
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct OldLog {
    copied_from: Option<String>,
    copied: usize,
    items: usize,
    names_folder: bool,
    left_out: Option<Reason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Reason {
    NoFolder,
    UnclearFolder,
}

impl OldLog {
    pub fn opened_by(first_line: &str, path: &Path) -> Option<Self> {
        let first = FirstLine::read(first_line)?;
        Some(Self::continued_from(&first, path).unwrap_or_default())
    }

    // why: 0.30 and 0.31 continue a chat in a new file that starts with a copy of the first, and don't say so
    fn continued_from(first: &FirstLine, path: &Path) -> Option<Self> {
        let copy = Items::open(path)?.1.copied_part();
        if copy.is_empty() {
            return None;
        }
        let sessions = path.ancestors().find(|p| p.ends_with("sessions"));
        let mut logs = Vec::new();
        collect_files_with_ext(sessions.or(path.parent())?, "jsonl", 5, &mut |p, _| {
            logs.push(p);
        });
        let found = logs
            .iter()
            .filter_map(|log| Older::compare(log, first, &copy));
        let (own, others): (Vec<_>, Vec<_>) = found.partition(|o| o.is_own_text);
        let is_elsewhere = own.iter().any(|o| o.first.repo != first.repo);
        // why: when the first chat is gone, the oldest copy of it keeps its text
        let from = own
            .into_iter()
            .max_by_key(|o| (o.same, o.first.time))
            .or_else(|| others.into_iter().min_by_key(|o| o.first.time))?;
        Some(Self {
            copied_from: Some(from.first.id),
            // why: the copy may still be growing, and its end shows by itself
            copied: if from.same == copy.len() {
                usize::MAX
            } else {
                from.same
            },
            left_out: is_elsewhere.then_some(Reason::UnclearFolder),
            ..Self::default()
        })
    }

    // why: the lines are read as if a newer version had written them
    pub fn modernise(&mut self, mut line: Value) -> Value {
        if !line.is_object() || line.get("payload").is_some() {
            return line;
        }
        if line.get("record_type").is_some() {
            if self.items > 0 {
                self.copied = self.copied.min(self.items);
            }
            return json!({"type": line["record_type"]});
        }
        if line.get("type").is_none() {
            let time = line["timestamp"].take();
            return json!({
                "type": "session_meta",
                "timestamp": time,
                "payload": {"id": line["id"], "forked_from_id": self.copied_from},
            });
        }
        self.items += 1;
        if let Some(folder) = folder_in(&line).map(str::to_string) {
            self.names_folder = true;
            line["cwd"] = folder.into();
        } else if !self.names_folder && !is_setup(&line) {
            self.left_out = Some(Reason::NoFolder);
        }
        json!({"type": "response_item", "payload": line})
    }

    pub fn is_in_copy(&self) -> bool {
        self.items <= self.copied
    }

    pub fn why_left_out(&self) -> Option<&'static str> {
        Some(match self.left_out? {
            Reason::NoFolder => NO_FOLDER,
            Reason::UnclearFolder => UNCLEAR_FOLDER,
        })
    }
}

// why: versions before this one read nothing in such a log and still saved a position in it
pub(crate) fn was_passed_over(path: &Path, position: &SourceCheckpoint) -> bool {
    !position.snapshot_hash.contains("\"old_form\":") && Items::open(path).is_some()
}

fn is_message(item: &Value) -> bool {
    item["type"] == "message"
}

fn is_setup(item: &Value) -> bool {
    let texts = codex_texts(Some(item), "content");
    is_message(item)
        && item["role"] != "assistant"
        && (item["role"] != "user" || codex_typed_texts(Some(item), &texts).is_empty())
}

fn folder_in(item: &Value) -> Option<&str> {
    if !is_message(item) || item["role"] != "user" {
        return None;
    }
    let texts = codex_texts(Some(item), "content");
    let is_about_folder = |t: &&&str| t.trim_start().starts_with("<environment_context>");
    let text = texts.iter().find(is_about_folder)?;
    let tagged = text
        .split_once("<cwd>")
        .and_then(|(_, rest)| rest.split_once("</cwd>"));
    let plain = || {
        let mut lines = text.lines();
        lines.find_map(|l| l.trim_start().strip_prefix("Current working directory: "))
    };
    let folder = tagged.map(|(folder, _)| folder).or_else(plain)?;
    Some(folder).filter(|f| !f.trim().is_empty())
}

struct FirstLine {
    id: String,
    time: DateTime<Utc>,
    repo: Option<String>,
}

impl FirstLine {
    fn read(line: &str) -> Option<Self> {
        let line: Value = serde_json::from_str(line).ok()?;
        let is_newer = ["type", "payload", "record_type"]
            .iter()
            .any(|key| line.get(key).is_some());
        if is_newer {
            return None;
        }
        Some(Self {
            id: line["id"].as_str().filter(|id| !id.is_empty())?.to_string(),
            time: parse_timestamp(line.get("timestamp"))?,
            repo: line["git"]["repository_url"].as_str().map(str::to_string),
        })
    }
}

enum Entry {
    Item(Value),
    Pause,
}

struct Items(BufReader<File>);

impl Items {
    fn open(path: &Path) -> Option<(FirstLine, Self)> {
        let (file, _) = open_regular_path(path, u64::MAX).ok()?;
        let mut lines = BufReader::new(file);
        let mut first = Vec::new();
        let mut start = (&mut lines).take(MAX_FIRST_LINE);
        start.read_until(b'\n', &mut first).ok()?;
        let first = FirstLine::read(std::str::from_utf8(&first).ok()?)?;
        Some((first, Self(lines)))
    }

    // why: Codex notes its state after each thing it writes, and it writes a copy in one go
    fn copied_part(self) -> Vec<Value> {
        let mut copy = Vec::new();
        for entry in self {
            match entry {
                Entry::Item(item) => copy.push(item),
                Entry::Pause if copy.is_empty() => {}
                Entry::Pause => break,
            }
        }
        if !is_copy(&copy) {
            copy.clear();
        }
        for item in &mut copy {
            make_comparable(item);
        }
        copy
    }
}

impl Iterator for Items {
    type Item = Entry;

    fn next(&mut self) -> Option<Entry> {
        let mut raw = Vec::new();
        self.0.read_until(b'\n', &mut raw).ok()?;
        let line: Value = serde_json::from_slice(&raw).ok()?;
        Some(if line.get("record_type").is_some() {
            Entry::Pause
        } else {
            Entry::Item(line)
        })
    }
}

fn is_copy(items: &[Value]) -> bool {
    items.iter().any(|i| folder_in(i).is_some()) && !items.iter().all(is_setup)
}

// why: the versions don't agree on writing an empty id
fn make_comparable(item: &mut Value) {
    if let Some(fields) = item.as_object_mut() {
        fields.retain(|key, value| key != "id" && !value.is_null());
    }
}

struct Older {
    first: FirstLine,
    same: usize,
    // why: a log that only starts with the same copy is no source of it
    is_own_text: bool,
}

impl Older {
    fn compare(path: &Path, newer: &FirstLine, copy: &[Value]) -> Option<Self> {
        let (first, entries) = Items::open(path)?;
        if first.id == newer.id || first.time >= newer.time {
            return None;
        }
        let mut same = 0;
        let mut its_copy = None;
        for entry in entries {
            match entry {
                Entry::Pause if its_copy.is_none() && same > 0 => {
                    its_copy = Some(if is_copy(&copy[..same]) { same } else { 0 });
                }
                Entry::Pause => {}
                Entry::Item(_) if same == copy.len() => break,
                Entry::Item(mut item) => {
                    make_comparable(&mut item);
                    if item != copy[same] {
                        return None;
                    }
                    same += 1;
                }
            }
        }
        is_copy(&copy[..same]).then_some(Self {
            first,
            same,
            is_own_text: its_copy.is_some_and(|n| same > n),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tapekeep_schema::{EventKind, HarnessKind, SessionLink, derive_session_uid};
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::{AdapterTier, DiscoveredSource, PollOutput, adapter_for};

    const STATE: &str = r#"{"record_type":"state"}"#;

    struct Home(TempDir);

    impl Home {
        fn new() -> Self {
            let dir = tempdir().unwrap();
            for name in ["api", "web"] {
                let git = dir.path().join(name).join(".git");
                fs::create_dir_all(&git).unwrap();
                let url = format!("[remote \"origin\"]\n\turl = git@github.com:acme/{name}.git\n");
                fs::write(git.join("config"), url).unwrap();
            }
            fs::create_dir_all(dir.path().join("sessions/2025/08/20")).unwrap();
            Self(dir)
        }

        fn folder(&self, name: &str) -> Value {
            let folder = self.0.path().join(name);
            says(
                "user",
                &format!(
                    "<environment_context>\n  <cwd>{}</cwd>\n</environment_context>",
                    folder.display()
                ),
            )
        }

        fn path(&self, id: &str) -> PathBuf {
            let name = format!("sessions/2025/08/20/rollout-{id}.jsonl");
            self.0.path().join(name)
        }

        fn write(&self, id: &str, minute: u32, repo: &str, parts: &[&[Value]]) {
            let first = json!({"id": id, "timestamp": format!("2025-08-20T10:{minute:02}:00.000Z"),
                "instructions": null, "git": {"repository_url": format!("git@github.com:acme/{repo}.git")}});
            let mut lines = vec![first.to_string(), STATE.into()];
            for part in parts {
                lines.extend(part.iter().map(Value::to_string));
                lines.push(STATE.into());
            }
            fs::write(self.path(id), lines.join("\n") + "\n").unwrap();
        }

        fn read(&self, id: &str, from: Option<&SourceCheckpoint>) -> PollOutput {
            let src = DiscoveredSource {
                source_id: id.into(),
                harness: HarnessKind::Codex,
                tier: AdapterTier::Tier1Verified,
                path: self.path(id),
                size_bytes: 0,
                note: String::new(),
                repo_slug: None,
            };
            let codex = adapter_for(HarnessKind::Codex).unwrap();
            codex.poll_incremental("ns", &src, from).unwrap()
        }
    }

    fn says(role: &str, text: &str) -> Value {
        json!({"type": "message", "id": null, "role": role, "content": [{"type": "input_text", "text": text}]})
    }

    fn texts(out: &PollOutput) -> Vec<&str> {
        let said = out
            .events
            .iter()
            .filter(|e| e.event_kind != EventKind::Meta);
        said.map(|e| e.text_body.as_str()).collect()
    }

    fn repo(out: &PollOutput) -> Option<&str> {
        out.sessions[0].repo_slug.as_deref()
    }

    #[test]
    fn an_old_log_is_read_with_its_commands_time_and_folder() {
        let home = Home::new();
        let plain = format!(
            "<environment_context>\nCurrent working directory: {}\nApproval policy: never\n</environment_context>",
            home.0.path().join("api").display()
        );
        for folder in [says("user", &plain), home.folder("api")] {
            let call = json!({"type": "function_call", "id": "fc_1", "name": "shell", "call_id": "c1",
                "arguments": "{\"command\":[\"bash\",\"-lc\",\"false\"]}"});
            let shell = json!({"type": "local_shell_call", "call_id": "c2", "status": "completed",
                "action": {"type": "exec", "command": ["ls"]}});
            let output = json!({"type": "function_call_output", "call_id": "c1",
                "output": "{\"output\":\"no\\n\",\"metadata\":{\"exit_code\":3,\"duration_seconds\":0.1}}"});
            let killed = json!({"type": "function_call_output", "call_id": "c2",
                "output": "failed in sandbox None with execution error: command was killed by a signal"});
            let prompt = says("user", "fix it");
            let answer = says("assistant", "done");
            home.write(
                "a",
                1,
                "api",
                &[
                    &[folder],
                    &[prompt],
                    &[call, output],
                    &[shell, killed],
                    &[answer],
                ],
            );
            let out = home.read("a", None);
            let said = texts(&out);
            assert_eq!((said[0], said[5]), ("fix it", "done"));
            assert!(said[1].starts_with("shell(") && said[1].contains("false"));
            assert!(said[3].starts_with("local_shell(") && said[3].contains("ls"));
            let codes = out
                .events
                .iter()
                .filter_map(|e| e.tool_call.as_ref()?.exit_code);
            assert_eq!(codes.collect::<Vec<_>>(), [3, 1]);
            assert_eq!(repo(&out), Some("github.com/acme/api"));
            assert_eq!(out.sessions[0].external_session_id, "a");
            assert_eq!(out.sessions[0].primary_model, None);
            let time = "2025-08-20T10:01:00+00:00";
            assert!(
                out.events
                    .iter()
                    .all(|e| e.occurred_at.to_rfc3339() == time)
            );
        }
    }

    #[test]
    fn a_chat_without_a_folder_before_its_first_prompt_is_left_out_for_that_reason() {
        let home = Home::new();
        let late = home.folder("api");
        home.write(
            "a",
            1,
            "api",
            &[&[says("user", "one")], &[late], &[says("user", "two")]],
        );
        let mut out = home.read("a", None);
        assert_eq!(repo(&out), Some(NO_FOLDER));
        assert_eq!(out.left_out_because(NO_FOLDER).len(), 1);
        assert!(out.held_chats().is_empty());
        let src = DiscoveredSource {
            source_id: "a".into(),
            harness: HarnessKind::Codex,
            tier: AdapterTier::Tier1Verified,
            path: home.path("a"),
            size_bytes: 0,
            note: String::new(),
            repo_slug: None,
        };
        out.hold_back(&src, None);
        assert!(out.events.is_empty() && out.sessions.is_empty());
        home.write("b", 2, "api", &[&[home.folder("api")]]);
        assert!(home.read("b", None).sessions.is_empty());
    }

    #[test]
    fn the_copy_that_starts_a_continued_chat_is_not_saved_again() {
        let home = Home::new();
        let chat = [
            home.folder("api"),
            says("user", "one"),
            says("assistant", "ok"),
        ];
        let more = [says("user", "two"), says("assistant", "fine")];
        let last = [says("user", "three")];
        let [folder, one, ok] = chat.clone();
        home.write("a", 1, "api", &[&[folder], &[one], &[ok]]);
        home.write("b", 2, "api", &[&chat, &more]);
        let both = [&chat[..], &more[..]].concat();
        home.write("c", 3, "api", &[&both, &last]);

        assert_eq!(texts(&home.read("a", None)), ["one", "ok"]);
        assert_eq!(texts(&home.read("b", None)), ["two", "fine"]);
        let third = home.read("c", None);
        assert_eq!(texts(&third), ["three"]);
        let parent = derive_session_uid("ns", HarnessKind::Codex, "b");
        assert_eq!(third.sessions[0].parent_session_uid, Some(parent));
        assert_eq!(third.sessions[0].parent_link, Some(SessionLink::Fork));

        fs::remove_file(home.path("b")).unwrap();
        assert_eq!(texts(&home.read("c", None)), ["two", "fine", "three"]);
        home.write("b", 2, "api", &[&chat, &more]);
        fs::remove_file(home.path("a")).unwrap();
        let first = home.read("b", None);
        assert_eq!(texts(&first), ["one", "ok", "two", "fine"]);
        assert_eq!(first.sessions[0].parent_session_uid, None);
        assert_eq!(texts(&home.read("c", None)), ["three"]);
    }

    #[test]
    fn a_chat_continued_in_another_repo_is_left_out_from_there_on() {
        let home = Home::new();
        let chat = [home.folder("api"), says("user", "one")];
        let [folder, one] = chat.clone();
        home.write("a", 1, "api", &[&[folder], &[one]]);
        home.write("b", 2, "web", &[&chat, &[says("user", "two")]]);
        home.write("c", 3, "api", &[&chat, &[says("user", "three")]]);
        assert_eq!(repo(&home.read("a", None)), Some("github.com/acme/api"));
        assert_eq!(repo(&home.read("b", None)), Some(UNCLEAR_FOLDER));
        let sibling = home.read("c", None);
        assert_eq!(repo(&sibling), Some("github.com/acme/api"));
        assert_eq!(texts(&sibling), ["three"]);
        fs::remove_file(home.path("a")).unwrap();
        let alone = home.read("b", None);
        assert_eq!(repo(&alone), Some("github.com/acme/api"));
        assert_eq!(texts(&alone), ["one", "two"]);
    }

    #[test]
    fn a_log_that_an_older_version_passed_over_is_read_from_the_start() {
        let home = Home::new();
        let parts = [&[home.folder("api")][..], &[says("user", "one")]];
        home.write("a", 1, "api", &parts);
        let mut position = home.read("a", None).next_checkpoint.unwrap();
        assert!(home.read("a", Some(&position)).events.is_empty());
        let mut saved: Value = serde_json::from_str(&position.snapshot_hash).unwrap();
        saved["reader"].as_object_mut().unwrap().remove("old_form");
        position.snapshot_hash = saved.to_string();
        assert_eq!(texts(&home.read("a", Some(&position))), ["one"]);
    }
}
