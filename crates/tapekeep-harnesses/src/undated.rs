use std::collections::HashSet;

use tapekeep_schema::{EventKind, EventRecord};

use crate::PollOutput;

const SUMMARY_OPENINGS: [&str; 7] = [
    "This session is being continued from a previous conversation",
    "Another language model started to solve this problem and produced a summary",
    "Context summary:",
    "[summary",
    "<state_snapshot>",
    "<conversation-summary>",
    "<conversation_summary>",
];

const RETELLING_FIELDS: [&str; 16] = [
    "todos",
    "oldTodos",
    "newTodos",
    "task_progress",
    "planContent",
    "cachedConversationSummary",
    "conversationSummary",
    "latestConversationSummary",
    "summarizedComposers",
    "diffHistories",
    "fileDiffTrajectories",
    "recentLocationsHistory",
    "recentlyViewedFiles",
    "relevantFiles",
    "multiFileLinterErrors",
    "diffsSinceLastApply",
];

const RETELLING_TOOLS: [&str; 13] = [
    "updateplan",
    "writeplan",
    "createplan",
    "exitplanmode",
    "exitplan",
    "getgoal",
    "tasklist",
    "taskget",
    "taskboundary",
    "trackerlisttasks",
    "trackervisualize",
    "summarizetask",
    "condense",
];

impl PollOutput {
    // why: every reader ends here, so none can forget the summaries, totals and plans
    pub(crate) fn mark_retelling(mut self) -> Self {
        let retelling = self.events.iter().filter(|e| retells(e));
        self.undated.extend(retelling.map(|e| e.event_uid.clone()));
        self
    }

    // why: a copied chat can start later than its messages, and only the first read still sees those
    pub(crate) fn mark_chats_with_older_entries(&mut self) {
        let older = self.sessions.iter().filter(|s| {
            let own = self
                .events
                .iter()
                .filter(|e| e.session_uid == s.session_uid);
            own.map(|e| e.occurred_at)
                .min()
                .is_some_and(|first| is_well_before(first, s.started_at))
        });
        let older: HashSet<String> = older.map(|s| s.session_uid.clone()).collect();
        self.undated.extend(older);
    }
}

pub(crate) fn is_well_before(
    entry: chrono::DateTime<chrono::Utc>,
    start: chrono::DateTime<chrono::Utc>,
) -> bool {
    (start - entry).num_milliseconds() >= 1000
}

// why: notices also hold what the tools say about the chat so far, and nobody misses them in an old one
pub(crate) fn retells(event: &EventRecord) -> bool {
    let text = event.text_body.trim_start();
    event.event_kind == EventKind::Meta
        || SUMMARY_OPENINGS.iter().any(|o| text.starts_with(o))
        || is_retelling_tool(event)
        || event.raw_verbatim_json.contains("<task_progress>")
        || RETELLING_FIELDS
            .iter()
            .any(|name| has_filled_field(&event.raw_verbatim_json, name))
}

fn is_retelling_tool(event: &EventRecord) -> bool {
    let Some(call) = &event.tool_call else {
        return false;
    };
    let mut name = call.tool_name.to_ascii_lowercase();
    if name.contains("todo") {
        return true;
    }
    name.retain(|c| c.is_ascii_alphanumeric());
    RETELLING_TOOLS.contains(&name.as_str())
        // why: Cline hands the whole story over with this one, the others only start a helper
        || name == "newtask" && has_filled_field(&event.raw_verbatim_json, "context")
}

// why: a quoted copy inside a string has a backslash before its quotes, so only real fields match
fn has_filled_field(json: &str, name: &str) -> bool {
    let quoted = format!("\"{name}\"");
    json.match_indices(&quoted).any(|(at, _)| {
        let Some(value) = json[at + quoted.len()..].trim_start().strip_prefix(':') else {
            return false;
        };
        let value = value.trim_start();
        let is_empty = ["[]", "{}", "\"\"", "null", "false"]
            .iter()
            .any(|empty| value.starts_with(empty));
        !is_empty && !json[..at].ends_with('\\')
    })
}
