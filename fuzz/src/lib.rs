mod databases;
mod files;

pub use databases::{cursor, goose};
pub use files::{claude_code, codex, gemini, goose_jsonl, json_lines, pi};

use std::path::PathBuf;

use tapekeep_harnesses::{AdapterTier, DiscoveredSource, PollOutput, adapter_for};
use tapekeep_schema::HarnessKind;

const MOST_READS: usize = 64;

fn source(harness: HarnessKind, path: PathBuf) -> DiscoveredSource {
    DiscoveredSource {
        source_id: "fuzz".into(),
        harness,
        tier: AdapterTier::Tier1Verified,
        path,
        size_bytes: 0,
        note: String::new(),
        repo_slug: None,
    }
}

// why: a reader that never says it is done would keep the collector busy for good, which no time limit on one read shows
fn read_all(source: &DiscoveredSource, mut last: PollOutput) -> PollOutput {
    let adapter = adapter_for(source.harness).unwrap();
    for _ in 0..MOST_READS {
        let before = last.next_checkpoint.clone();
        match adapter.poll_incremental("fuzz", source, before.as_ref()) {
            Ok(next) if next.more => last = next,
            Ok(next) => return next,
            Err(_) => return PollOutput::default(),
        }
    }
    panic!("still not finished after {MOST_READS} reads");
}
