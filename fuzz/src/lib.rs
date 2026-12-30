mod databases;
mod files;

pub use databases::{cursor, goose, grok, opencode};
pub use files::{
    aider, amp, antigravity, claude_code, cline, codex, copilot, gemini, goose_jsonl, grok_log,
    json_lines, pi,
};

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn all_fuzz_targets_handle_their_seeds_and_shared_samples_without_panicking() {
        type FuzzTarget = (&'static str, fn(&[u8]));
        let targets: &[FuzzTarget] = &[
            ("claude_code", claude_code),
            ("codex", codex),
            ("pi", pi),
            ("json_lines", json_lines),
            ("cursor", cursor),
            ("gemini", gemini),
            ("goose", goose),
            ("goose_jsonl", goose_jsonl),
            ("copilot", copilot),
            ("cline", cline),
            ("amp", amp),
            ("grok_log", grok_log),
            ("antigravity", antigravity),
            ("aider", aider),
            ("opencode", opencode),
            ("grok", grok),
        ];
        let seeds_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("seeds");
        let shared_dir = seeds_root.join("shared");
        let shared: Vec<Vec<u8>> = std::fs::read_dir(&shared_dir)
            .unwrap()
            .filter_map(|e| std::fs::read(e.ok()?.path()).ok())
            .collect();
        assert!(!shared.is_empty());

        for (name, runner) in targets {
            let own_dir = seeds_root.join(name);
            let own: Vec<Vec<u8>> = std::fs::read_dir(&own_dir)
                .unwrap_or_else(|e| panic!("missing seed dir for {name}: {e}"))
                .filter_map(|e| std::fs::read(e.ok()?.path()).ok())
                .collect();
            assert!(!own.is_empty(), "empty seed dir for {name}");
            for data in own.iter().chain(&shared) {
                runner(data);
            }
        }
    }
}
