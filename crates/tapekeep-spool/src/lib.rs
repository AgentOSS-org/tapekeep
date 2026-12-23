mod collector;
mod old_queue;
mod pieces;
mod queue;
mod status;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use collector::{Answer, Collector, Settled, Upload};
pub use queue::{ImportMemory, Limits, Queue};
pub use status::{ForServer, QueueStatus, SetAside};

pub const DEFAULT_MAX_SPOOL_BYTES: u64 = 512 * 1024 * 1024;
pub const HARD_MAX_SPOOL_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum SpoolError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("upload queue database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("schema/compression error: {0}")]
    Schema(#[from] tapekeep_schema::SchemaError),
    #[error("upload queue is full ({used_bytes} of {cap_bytes} bytes)")]
    Full { used_bytes: u64, cap_bytes: u64 },
    #[error("refusing to queue a batch that was not checked for secrets")]
    UnredactedBatchRefused,
}

impl SpoolError {
    pub fn is_about_this_batch(&self) -> bool {
        matches!(
            self,
            Self::Serde(_) | Self::Schema(_) | Self::UnredactedBatchRefused
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverflowPolicy {
    BackpressurePause,
    DropOldest,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCheckpoint {
    pub source_id: String,
    pub harness: String,
    pub path: String,
    pub dev_id: u64,
    pub inode: u64,
    pub header_blake3: String,
    pub byte_offset: u64,
    pub line_num: u64,
    pub last_rowid: i64,
    pub last_updated_ts: i64,
    pub snapshot_hash: String,
    pub mtime_ns: i64,
    pub size_bytes: u64,
}
