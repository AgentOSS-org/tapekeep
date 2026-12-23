use std::fmt;

use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::parsers::{exit_code_in, same_bits};

// why: a script can print the results of several commands
pub(crate) fn worst_codex_exit_code(texts: &[&str]) -> Option<i32> {
    texts
        .iter()
        .filter_map(|text| codex_exit_code(text))
        .reduce(worse)
}

fn worse(one: i32, other: i32) -> i32 {
    if one == 0 { other } else { one }
}

pub(crate) fn codex_exit_code(text: &str) -> Option<i32> {
    let text = text.trim();
    if text.starts_with(['{', '[']) {
        return code_in_json(text);
    }
    let start = text
        .char_indices()
        .nth(600)
        .map_or(text, |(i, _)| &text[..i]);
    // why: what follows is printed by the command, which can print the code of another one
    let header = start.split("\nOutput:\n").next().unwrap_or(start);
    ["Process exited with code ", "Exit code: ", "exit status: "]
        .iter()
        .find_map(|mark| number_after(header, mark))
        .or_else(|| {
            let (_, printed) = text.strip_prefix("Script ")?.split_once("\nOutput:\n")?;
            let printed = printed.trim_start();
            printed.starts_with('{').then(|| code_in_json(printed))?
        })
}

fn number_after(text: &str, mark: &str) -> Option<i32> {
    let rest = text.split_once(mark)?.1.trim_start();
    let is_number = |c: char| c.is_ascii_digit() || c == '-';
    exit_code_in(rest.split(|c| !is_number(c)).next()?)
}

fn code_in_json(text: &str) -> Option<i32> {
    match serde_json::from_str(text) {
        Ok(Told::Result(code)) => Some(code),
        Ok(_) => None,
        // why: Codex cuts long texts in the middle, and such JSON has no end
        Err(_) => number_after(text.split("\"output\":").next()?, "\"exit_code\":"),
    }
}

enum Told {
    Nothing,
    Number(i64),
    Code(i32),
    Result(i32),
}

impl<'de> Deserialize<'de> for Told {
    fn deserialize<D: Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
        json.deserialize_any(ToldVisitor)
    }
}

struct ToldVisitor;

impl<'de> Visitor<'de> for ToldVisitor {
    type Value = Told;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_i64<E>(self, n: i64) -> Result<Told, E> {
        Ok(Told::Number(n))
    }

    fn visit_u64<E>(self, n: u64) -> Result<Told, E> {
        Ok(i64::try_from(n).map_or(Told::Nothing, Told::Number))
    }

    fn visit_f64<E>(self, _: f64) -> Result<Told, E> {
        Ok(Told::Nothing)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Told, E> {
        Ok(Told::Nothing)
    }

    fn visit_str<E>(self, _: &str) -> Result<Told, E> {
        Ok(Told::Nothing)
    }

    fn visit_unit<E>(self) -> Result<Told, E> {
        Ok(Told::Nothing)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Told, A::Error> {
        let mut result = None;
        while let Some(told) = items.next_element()? {
            result = with(result, &told);
        }
        Ok(result.map_or(Told::Nothing, Told::Result))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Told, A::Error> {
        let (mut code, mut has_output, mut result) = (None, false, None);
        while let Some(key) = fields.next_key::<String>()? {
            if key == "output" {
                fields.next_value::<IgnoredAny>()?;
                has_output = true;
                continue;
            }
            match (key.as_str(), fields.next_value()?) {
                ("exit_code", Told::Number(n)) => code = same_bits(n),
                ("metadata", Told::Code(n)) => code = Some(n),
                (_, told) => result = with(result, &told),
            }
        }
        let own = code.filter(|_| has_output).map(Told::Result);
        let own = own
            .or_else(|| code.map(Told::Code))
            .unwrap_or(Told::Nothing);
        Ok(with(result, &own).map_or(own, Told::Result))
    }
}

fn with(result: Option<i32>, told: &Told) -> Option<i32> {
    match told {
        Told::Result(code) => Some(result.map_or(*code, |r| worse(r, *code))),
        _ => result,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_code_behind_a_long_output_is_found() {
        for len in [0, 10, 599, 600, 5_000, 1_000_000] {
            let output = "é".repeat(len);
            let metadata = json!({"exit_code": 101, "duration_seconds": 1.5});
            for text in [
                format!(r#"{{"output":"{output}","metadata":{metadata}}}"#),
                format!(r#"{{"output":"{output}","exit_code":101}}"#),
                format!(
                    r#"[{{"output":"{output}","exit_code":0}},{{"output":"","exit_code":101}}]"#
                ),
                format!(r#"{{"lint":{{"output":"{output}","exit_code":101}},"note":"x"}}"#),
                format!("Process exited with code 101\nOutput:\n{output}"),
                format!("Exit code: 101\nWall time: 1 seconds\nOutput:\n{output}"),
            ] {
                assert_eq!(codex_exit_code(&text), Some(101), "{len} {:.60}", text);
            }
        }
    }

    #[test]
    fn a_result_that_the_command_printed_is_not_its_own() {
        let old = json!({"output": "boom", "metadata": {"exit_code": 1, "duration_seconds": 0.1}});
        let new = json!({"wall_time_seconds": 0.1, "exit_code": 1, "output": "boom"});
        for quoted in [&old, &new] {
            let plain = quoted.to_string();
            let pretty = serde_json::to_string_pretty(quoted).unwrap();
            for printed in [&plain, &pretty, &format!("log:\n{plain}\nexit status: 1")] {
                let wrapped = json!({"output": printed, "metadata": {"exit_code": 0}});
                let result = json!({"exit_code": 0, "output": printed});
                for text in [
                    wrapped.to_string(),
                    result.to_string(),
                    format!("Exit code: 0\nWall time: 0 seconds\nOutput:\n{printed}"),
                    format!("Chunk ID: 1\nProcess exited with code 0\nOutput:\n{printed}"),
                ] {
                    assert_eq!(codex_exit_code(&text), Some(0), "{text}");
                }
                let running = format!("Process running with session ID 7\nOutput:\n{printed}");
                assert_eq!(codex_exit_code(&running), None);
            }
            let told = format!("The log says {plain}");
            assert_eq!(codex_exit_code(&told), None);
        }
    }

    #[test]
    fn json_that_is_no_result_has_no_code() {
        for value in [
            json!({"exit_code": 1}),
            json!({"jobs": [{"name": "build", "exit_code": 1}]}),
            json!({"metadata": {"exit_code": 1}}),
            json!({"exit_code": "1", "output": ""}),
            json!({"exit_code": null, "output": ""}),
            json!({"exit_code": 1.5, "output": ""}),
            json!([1, "exit_code", true]),
        ] {
            assert_eq!(codex_exit_code(&value.to_string()), None, "{value}");
        }
    }

    #[test]
    fn a_script_tells_the_worst_code_of_its_commands() {
        let header = "Script completed\nWall time 0.1 seconds\nOutput:\n";
        let (good, bad) = (
            r#"{"exit_code":0,"output":""}"#,
            r#"{"exit_code":2,"output":"boom"}"#,
        );
        assert_eq!(worst_codex_exit_code(&[header, good, bad]), Some(2));
        assert_eq!(worst_codex_exit_code(&[header, bad, good]), Some(2));
        assert_eq!(
            worst_codex_exit_code(&[header, "no code here", good]),
            Some(0)
        );
        assert_eq!(
            worst_codex_exit_code(&[header, &format!("seen: {bad}")]),
            None
        );
        assert_eq!(codex_exit_code(&format!("{header}\n{bad}")), Some(2));
        assert_eq!(worst_codex_exit_code(&[header]), None);
        assert_eq!(worst_codex_exit_code(&[]), None);
    }

    #[test]
    fn a_result_that_was_cut_keeps_its_code() {
        let cut = r#"{"wall_time_seconds":0.1,"exit_code":2,"output":"a\…9 tokens truncated…z"#;
        assert_eq!(codex_exit_code(cut), Some(2));
        let quoted = r#"{"output":"\"exit_code\":2 …9 tokens truncated…"#;
        assert_eq!(codex_exit_code(quoted), None);
    }
}
