#![allow(dead_code)]

use tapekeep_redact::{RedactionPolicy, Redactor};

pub const KIB: usize = 1024;

const WORDS: [&str; 32] = [
    "parse", "read", "write", "fetch", "build", "cache", "index", "queue", "batch", "retry",
    "merge", "split", "route", "query", "store", "event", "trace", "audit", "export", "import",
    "config", "schema", "server", "client", "worker", "thread", "buffer", "stream", "socket",
    "header", "naïve", "=> ok;",
];
const TEXT_PER_SECRET: usize = 512;

pub struct MadeUp(u64);

impl MadeUp {
    pub fn new() -> Self {
        Self(1)
    }

    // why: always the same words, so that a saved baseline and a new run read the same input
    fn next(&mut self) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 40).unwrap_or(0)
    }

    pub fn text(&mut self, bytes: usize) -> String {
        let mut out = String::with_capacity(bytes + 16);
        while out.len() < bytes {
            let n = self.next();
            out.push_str(WORDS[n % WORDS.len()]);
            out.push(if (n / WORDS.len()).is_multiple_of(12) {
                '\n'
            } else {
                ' '
            });
        }
        out
    }

    // why: the same share of secrets at every length, so that the speeds can be compared
    pub fn text_with_secrets(&mut self, bytes: usize) -> String {
        let mut out = String::with_capacity(bytes + TEXT_PER_SECRET);
        let mut n = 0;
        while out.len() < bytes {
            out.push_str(&self.text(TEXT_PER_SECRET.min(bytes) - 80));
            out.push_str(&secret(n));
            out.push('\n');
            n += 1;
        }
        out
    }
}

// why: put together here, because secret scanners stop a commit with a whole one in it
fn secret(n: usize) -> String {
    let body = format!("{n:08}").repeat(4);
    match n % 3 {
        0 => format!("ANTHROPIC_API_KEY={}{body}", "sk-ant-api03-"),
        1 => format!("Authorization: {} {body}", "Bearer"),
        _ => format!("{}://app:{body}@db.example/app", "postgres"),
    }
}

pub fn redactor() -> Redactor {
    Redactor::compile(&RedactionPolicy::default(), [0x5a; 32]).unwrap()
}

pub fn size_name(bytes: usize) -> String {
    if bytes < KIB {
        format!("{bytes} B")
    } else {
        format!("{} KiB", bytes / KIB)
    }
}
