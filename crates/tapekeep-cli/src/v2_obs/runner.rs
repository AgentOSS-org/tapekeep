use std::io::{self, ErrorKind};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;
use tapekeep_redact::Redactor;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

use super::{Case, CaseResult, Run};

// Bound memory even when a command writes indefinitely.
const MAX_STREAM: u64 = 256 * 1024;

#[derive(Default)]
struct Capture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    code: Option<i32>,
    failure: Option<String>,
}

async fn read_stream(stream: impl AsyncRead + Unpin, buf: &mut Vec<u8>) -> io::Result<()> {
    let read = stream.take(MAX_STREAM + 1).read_to_end(buf).await?;
    if read as u64 > MAX_STREAM {
        buf.clear();
        return Err(io::Error::other("command output exceeded 256 KiB"));
    }
    Ok(())
}

async fn capture(run: &Run, input: &[u8]) -> Result<Capture> {
    #[cfg(unix)]
    let mut shell = {
        let mut shell = Command::new("/bin/sh");
        shell.process_group(0).arg("-c");
        shell
    };
    #[cfg(windows)]
    let mut shell = {
        let mut shell = Command::new("cmd.exe");
        shell.args(["/D", "/S", "/C"]);
        shell
    };
    let mut child = shell
        .arg(&run.cmd)
        .env_remove("TAPEKEEP_TOKEN")
        .env_remove("TAPEKEEP_READ_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start evaluator shell")?;
    let pid = child.id();
    let mut stdin = child.stdin.take().context("missing evaluator stdin")?;
    let stdout = child.stdout.take().context("missing evaluator stdout")?;
    let stderr = child.stderr.take().context("missing evaluator stderr")?;
    let mut out = Capture::default();
    let write = async move {
        match stdin.write_all(input).await {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    };
    let exchange = async {
        tokio::try_join!(
            write,
            read_stream(stdout, &mut out.stdout),
            read_stream(stderr, &mut out.stderr),
            child.wait()
        )
    };
    out.failure = match timeout(Duration::from_secs(run.timeout_secs), exchange).await {
        Ok(Ok((_, _, _, status))) => {
            out.code = status.code();
            return Ok(out);
        }
        Ok(Err(e)) => Some(e.to_string()),
        Err(_) => Some(format!("timed out after {}s", run.timeout_secs)),
    };
    // A shell's children can keep the pipes open after the shell exits.
    #[cfg(unix)]
    if let Some(group) = pid
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        use rustix::process::{Signal, kill_process_group};
        let _ = kill_process_group(group, Signal::KILL);
    }
    #[cfg(windows)]
    if let Some(id) = pid {
        let _ = Command::new("taskkill.exe")
            .args(["/T", "/F", "/PID", &id.to_string()])
            .output()
            .await;
    }
    let _ = child.kill().await;
    Ok(out)
}

fn assertions(expected: &Value, output: &Value, code: Option<i32>) -> bool {
    let Some(code) = code else { return false };
    if let Some(expected_code) = expected.get("exit_code") {
        if expected_code.as_i64() != Some(i64::from(code)) {
            return false;
        }
    } else if code != 0 {
        return false;
    }
    if let Some(equals) = expected.get("equals")
        && output != equals
    {
        return false;
    }
    match expected
        .get("contains")
        .or_else(|| expected.is_string().then_some(expected))
    {
        Some(needle) => {
            let text = super::cell(output);
            let contains = |n: &Value| n.as_str().is_some_and(|s| text.contains(s));
            needle
                .as_array()
                .map_or_else(|| contains(needle), |all| all.iter().all(contains))
        }
        None => true,
    }
}

fn judge(case: Case, out: Capture, latency_ms: u64) -> CaseResult {
    let text = String::from_utf8_lossy(&out.stdout);
    let mut value = serde_json::from_str::<Value>(&text)
        .unwrap_or_else(|_| Value::String(text.trim_end_matches(['\r', '\n']).to_owned()));
    let mut passed = None;
    let mut score = None;
    let mut cost_usd = None;
    let mut errors = Vec::new();
    if let Some(failure) = out.failure {
        errors.push(failure);
    } else if out.code.is_none() {
        errors.push("command terminated by signal".to_string());
    }
    if value.get("output").is_some() {
        passed = value["passed"].as_bool();
        score = value["score"].as_f64();
        cost_usd = value["cost_usd"].as_f64();
        if (!value["passed"].is_null() && passed.is_none())
            || (!value["score"].is_null() && score.is_none())
            || (!value["cost_usd"].is_null() && cost_usd.is_none_or(|c| c < 0.0))
        {
            errors.push("invalid evaluator verdict, score or cost".into());
            cost_usd = None;
        }
        value = value["output"].take();
    }
    let passed = errors.is_empty()
        && match passed {
            Some(verdict) => verdict && out.code == Some(0),
            None => assertions(&case.expected, &value, out.code),
        };
    if !passed
        && let Some(code) = out.code
        && code != 0
    {
        errors.push(format!("exit code {code}"));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.trim().is_empty() {
        errors.push(stderr.trim().into());
    }
    CaseResult {
        item_uid: case.item_uid,
        output_json: value,
        passed,
        score_num: score.unwrap_or(if passed { 1.0 } else { 0.0 }),
        latency_ms,
        cost_usd,
        error_text: (!errors.is_empty()).then(|| errors.join("\n")),
    }
}

pub(super) async fn evaluate(run: &Run, case: Case, redactor: &Redactor) -> Result<CaseResult> {
    let mut input = serde_json::to_vec(&case)?;
    input.push(b'\n');
    let start = Instant::now();
    let out = capture(run, &input).await?;
    let latency = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut result = judge(case, out, latency);
    // Run assertions locally on the original output, then scrub before upload.
    let clean = redactor.scrub_json_str(&result.output_json.to_string(), false)?;
    result.output_json = serde_json::from_str(&clean.text)?;
    if let Some(error) = &mut result.error_text {
        *error = redactor.scrub_text(error, false).text;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn assertions_require_all_checks_and_an_exit_code() {
        let expected = json!({"contains":["ok","yes"], "exit_code":2, "equals":{"ok":"yes"}});
        let answer = json!({"ok":"yes"});
        assert!(assertions(&expected, &answer, Some(2)));
        assert!(!assertions(&expected, &answer, Some(0)));
        assert!(!assertions(&expected, &json!("ok yes"), Some(2)));
        assert!(!assertions(&json!({}), &answer, None));
        assert!(!assertions(&json!({"contains":"no"}), &answer, Some(0)));
        assert!(!assertions(&json!({"contains":null}), &answer, Some(0)));
        assert!(assertions(&json!("yes"), &answer, Some(0)));
    }

    #[test]
    fn envelope_preserves_values_but_cannot_pass_a_crash() {
        let evaluate = |code: i32, passed: Value| {
            let case = serde_json::from_value(json!({"item_uid":"i","title":"t","input_json":{}}))
                .unwrap();
            let stdout = json!({"passed":passed,"score":0.25,"cost_usd":0.4,"output":[true]})
                .to_string()
                .into_bytes();
            judge(
                case,
                Capture {
                    code: Some(code),
                    stdout,
                    ..Capture::default()
                },
                18,
            )
        };
        let ok = evaluate(0, json!(true));
        assert!(ok.passed);
        assert_eq!(ok.output_json, json!([true]));
        assert_eq!(
            (ok.score_num, ok.cost_usd, ok.latency_ms),
            (0.25, Some(0.4), 18)
        );
        assert!(!evaluate(1, json!(true)).passed);
        assert!(!evaluate(0, json!(false)).passed);
        assert!(!evaluate(0, json!("no")).passed);
    }
}
