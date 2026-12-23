use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tapekeep_schema::HarnessKind;

use crate::ClientConfig;
use crate::collect::{load_for_status, save_for_status};

const FILE: &str = "older-chats.json";

// why: nothing may be left out for a team without a word, and the readers do not see these chats again
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct OlderChats {
    border: Option<DateTime<Utc>>,
    chats: HashSet<String>,
    kept_whole: BTreeSet<HarnessKind>,
}

impl OlderChats {
    pub fn add(&mut self, tool: HarnessKind, chats: HashSet<String>) {
        if !chats.is_empty() && dates_only_the_chat(tool).is_some() {
            self.kept_whole.insert(tool);
        }
        self.chats.extend(chats);
    }

    pub fn save(self, state_dir: &Path, border: Option<DateTime<Utc>>) {
        if border.is_none() || self.chats.is_empty() {
            return;
        }
        let mut all = Self::load(state_dir, border);
        let known = all.chats.len();
        all.chats.extend(self.chats);
        if all.chats.len() > known {
            all.kept_whole.extend(self.kept_whole);
            save_for_status(state_dir, FILE, &[all]);
        }
    }

    pub fn of(state_dir: &Path, cfg: &ClientConfig) -> Self {
        Self::load(state_dir, cfg.send_from)
    }

    fn load(state_dir: &Path, border: Option<DateTime<Utc>>) -> Self {
        let mut known: Vec<Self> = load_for_status(state_dir, FILE);
        known.retain(|l| l.border == border && border.is_some());
        known.pop().unwrap_or_else(|| Self {
            border,
            ..Self::default()
        })
    }

    pub fn count(&self) -> usize {
        self.chats.len()
    }

    pub fn describe(&self) -> Option<String> {
        let how_many = match self.count() {
            0 => return None,
            1 => "1 chat, or its beginning, is".into(),
            n => format!("{n} chats, or their beginnings, are"),
        };
        let mut line = format!(
            "{how_many} from before you joined. Your team doesn't get that, it stays on this computer."
        );
        for tool in self
            .kept_whole
            .iter()
            .filter_map(|t| dates_only_the_chat(*t))
        {
            line.push_str(&format!(
                " {tool} doesn't say when a message was written, so a chat that began before stays here whole."
            ));
        }
        Some(line)
    }
}

fn dates_only_the_chat(tool: HarnessKind) -> Option<&'static str> {
    match tool {
        HarnessKind::Aider => Some("Aider"),
        HarnessKind::Amp => Some("Amp"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_chat_counts_once_and_a_new_border_starts_again() {
        let dir = tempfile::tempdir().unwrap();
        let add = |border, tool, chats: &[&str]| {
            let mut older = OlderChats::default();
            older.add(tool, chats.iter().map(|c| (*c).to_string()).collect());
            older.save(dir.path(), border);
        };
        let said = |border| {
            let cfg = ClientConfig {
                send_from: border,
                ..ClientConfig::default()
            };
            OlderChats::of(dir.path(), &cfg).describe()
        };
        let first = Some(Utc::now());
        assert_eq!(said(first), None);
        add(first, HarnessKind::Codex, &["a", "b"]);
        add(first, HarnessKind::Codex, &["b"]);
        assert!(
            said(first)
                .unwrap()
                .starts_with("2 chats, or their beginnings, are from")
        );
        assert!(!said(first).unwrap().contains("whole"));
        add(first, HarnessKind::Aider, &["c"]);
        assert!(said(first).unwrap().starts_with("3 chats"));
        assert!(said(first).unwrap().contains(" Aider doesn't say when"));

        let second = Some(Utc::now() + chrono::Duration::seconds(1));
        assert_eq!(said(second), None);
        add(second, HarnessKind::Codex, &["a"]);
        assert!(
            said(second)
                .unwrap()
                .starts_with("1 chat, or its beginning, is from")
        );
        add(None, HarnessKind::Codex, &["a"]);
        assert_eq!(said(None), None);
    }
}
