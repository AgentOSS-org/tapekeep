use std::io::BufRead;

// why: the first round keeps nearly everything; the second also cuts lines made of many small values
const ROUNDS: [Round; 2] = [
    Round {
        string: 64 * 1024,
        container: usize::MAX,
    },
    Round {
        string: 1024,
        container: 256 * 1024,
    },
];

struct Round {
    string: usize,
    container: usize,
}

#[derive(PartialEq)]
enum Cut {
    Nothing,
    String,
    Container,
}

// why: a value goes completely, because half a secret no longer matches its redaction rule
pub(crate) fn shorten_json_line<R: BufRead>(
    mut from_start: impl FnMut() -> std::io::Result<R>,
    max: usize,
) -> std::io::Result<Option<String>> {
    for round in &ROUNDS {
        if let Some(line) = shorten(&mut from_start()?, round, max)? {
            return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
        }
    }
    Ok(None)
}

fn shorten(
    source: &mut impl BufRead,
    round: &Round,
    max: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut string_start = None;
    let mut escaped = false;
    let mut cut = Cut::Nothing;
    let (mut dropped, mut depth) = (0u64, 0u32);
    loop {
        let buf = source.fill_buf()?;
        if buf.is_empty() {
            return Ok(None);
        }
        let used = buf.len();
        for (i, &b) in buf.iter().enumerate() {
            if b == b'\n' {
                source.consume(i + 1);
                return Ok(Some(out).filter(|o| cut == Cut::Nothing && o.len() <= max));
            }
            if cut == Cut::Nothing {
                out.push(b);
            } else {
                dropped += 1;
            }
            let mut closed = false;
            if let Some(start) = string_start {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    string_start = None;
                    closed = cut == Cut::String;
                }
                if cut == Cut::Nothing && out.len() - start > round.string {
                    dropped = (out.len() - start) as u64;
                    out.truncate(start);
                    cut = Cut::String;
                    closed = string_start.is_none();
                }
            } else {
                match b {
                    b'"' => string_start = Some(out.len().saturating_sub(1)),
                    b'{' | b'[' if cut == Cut::Container => depth += 1,
                    b'}' | b']' if cut == Cut::Container => {
                        depth -= 1;
                        closed = depth == 0;
                    }
                    b'{' | b'[' => open.push(out.len() - 1),
                    b'}' | b']' => {
                        open.pop();
                    }
                    _ => {}
                }
            }
            if closed {
                let quotes = if cut == Cut::String { 2 } else { 0 };
                dropped -= quotes;
                let note = format!("\"[Tapekeep left out {dropped} bytes]\"");
                out.extend_from_slice(note.as_bytes());
                cut = Cut::Nothing;
            }
            if cut == Cut::Nothing
                && string_start.is_none()
                && let Some(&start) = open.last()
                && out.len() - start > round.container
            {
                dropped = (out.len() - start) as u64;
                out.truncate(start);
                open.pop();
                cut = Cut::Container;
                depth = 1;
            }
            if out.len() > max {
                return Ok(None);
            }
        }
        source.consume(used);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const MAX: usize = 3_670_016;

    fn shortened(line: &Value) -> Value {
        let line = format!("{line}\n{{\"next\":1}}\n");
        let short = shorten_json_line(|| Ok(line.as_bytes()), MAX).unwrap();
        serde_json::from_str(&short.unwrap()).unwrap()
    }

    #[test]
    fn long_values_leave_whole_and_everything_else_stays() {
        let big = r#"a "quoted" \ tail"#.repeat(300_000);
        let out = shortened(&json!({
            "uuid": "u1", "k": [1, {"text": big, "e": "\\"}],
            "message": {"id": "m", "usage": {"output_tokens": 7}, "say": "x".repeat(60_000)},
        }));
        assert_eq!(out["uuid"], "u1");
        assert_eq!(out["message"]["usage"]["output_tokens"], 7);
        assert_eq!(out["message"]["say"].as_str().unwrap().len(), 60_000);
        assert_eq!(out["k"][1]["e"], "\\");
        let note = out["k"][1]["text"].as_str().unwrap();
        assert!(
            note.starts_with("[Tapekeep left out ") && note.len() < 50,
            "{note}"
        );
    }

    #[test]
    fn a_line_of_many_small_values_is_shortened_too() {
        let bytes: Vec<u32> = (0..2_000_000).map(|i| i % 256).collect();
        let rows: Vec<Value> = (0..5_000)
            .map(|i| json!({"i": i, "t": "y".repeat(990)}))
            .collect();
        let out = shortened(&json!({
            "uuid": "u1", "file": {"type": "Buffer", "data": bytes}, "rows": rows,
            "message": {"id": "m", "usage": {"output_tokens": 7}},
        }));
        assert_eq!(out["uuid"], "u1");
        assert_eq!(out["file"]["type"], "Buffer");
        assert!(out["file"]["data"].is_string() && out["rows"].is_string());
        assert_eq!(out["message"]["usage"]["output_tokens"], 7);
    }

    #[test]
    fn text_that_is_not_json_is_given_up_without_filling_memory() {
        let line = format!("{}\n", "z".repeat(MAX + 10));
        assert!(
            shorten_json_line(|| Ok(line.as_bytes()), MAX)
                .unwrap()
                .is_none()
        );
    }
}
