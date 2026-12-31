use serde::{Deserialize, Serialize};

pub const STALE_AFTER_SECS: i64 = 180;
pub const MAX_HEARTBEAT_BYTES: usize = 4 * 1024;
pub const MAX_CLIENT_ID_BYTES: usize = 128;
pub const MAX_COLLECTOR_VERSION_BYTES: usize = 64;
pub const DEFAULT_CLIENT_ID: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectorStatus {
    #[default]
    Active,
    Stopped,
}

impl CollectorStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Stopped => "stopped",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collector_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatAck {
    pub ok: bool,
    pub server_time: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingState {
    Recording,
    Stopped,
    Offline,
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeveloperStatus {
    pub actor_handle: String,
    pub state: RecordingState,
    pub last_seen_at: Option<String>,
    pub last_upload_at: Option<String>,
    pub active_collectors: i64,
    pub is_self: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectorsStatus {
    pub server_time: String,
    pub stale_after_secs: i64,
    pub self_handle: String,
    pub developers: Vec<DeveloperStatus>,
}

pub fn is_printable(text: &str, most: usize) -> bool {
    (1..=most).contains(&text.len()) && text.bytes().all(|b| matches!(b, b' '..=b'~'))
}
