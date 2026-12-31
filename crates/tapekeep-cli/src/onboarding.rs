use std::io::{self, BufRead, Write};
use std::path::Path;

use crate::Client;
use crate::own_server::proven_url;
use crate::tables::for_reader;
use serde_json::{Value, json};
use tapekeep_redact::Redactor;
use tapekeep_schema::{
    ApiErrorEnvelope, E_AUTH_REQUIRED, E_FEEDBACK_DISABLED, E_INTERNAL, E_INVALID_INPUT,
    E_SERVER_UNREACHABLE, E_USAGE, FeedbackCategory, FeedbackChallenge, FeedbackSubmission,
    MAX_FEEDBACK_BODY_BYTES, PROTOCOL_HEADER, PROTOCOL_VERSION, exit_code_for_error_code,
    solve_feedback_pow,
};

pub const DEFAULT_FEEDBACK_URL: &str = "https://tapekeep.dev/api/feedback";

const STOPPED: &str = "E_STOPPED";

#[derive(Debug)]
pub struct CliError {
    pub code: String,
    pub message: String,
    pub hint: String,
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

impl CliError {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            hint: hint.into(),
        }
    }

    // why: somebody who changed their mind has made no error
    pub fn stopped(message: &str) -> Self {
        Self::new(STOPPED, message, "")
    }

    pub fn exit_code(&self) -> i32 {
        if self.code == STOPPED {
            return 130;
        }
        exit_code_for_error_code(&self.code)
    }

    pub fn print_stderr(&self, json_mode: bool) {
        if json_mode {
            let env = ApiErrorEnvelope::new(&self.code, &self.message, &self.hint);
            if let Ok(s) = serde_json::to_string(&env) {
                eprintln!("{s}");
                return;
            }
        }
        if self.code == STOPPED {
            eprintln!("{}", for_reader(&self.message));
            return;
        }
        // why: the message can repeat what a server answered
        eprintln!("error [{}]: {}", self.code, for_reader(&self.message));
        if !self.hint.is_empty() {
            eprintln!("hint: {}", for_reader(&self.hint));
        }
    }
}

pub fn scrub_feedback_text(redactor: &Redactor, raw: &str) -> String {
    let mut s = redactor.scrub_text(raw, false).text;
    for env_key in ["HOME", "USERPROFILE", "USER", "USERNAME"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if trimmed.len() >= 3 {
                let replacement = if env_key == "HOME" || env_key == "USERPROFILE" {
                    "<HOME>"
                } else {
                    "<USER>"
                };
                s = s.replace(trimmed, replacement);
            }
        }
    }
    s
}

pub fn build_redacted_feedback(
    redactor: &Redactor,
    category: FeedbackCategory,
    summary: &str,
    repro: &str,
    error_codes: Vec<String>,
    doctor_excerpt: &str,
) -> Result<FeedbackSubmission, CliError> {
    let clean_summary = scrub_feedback_text(redactor, summary.trim());
    if clean_summary.is_empty() {
        return Err(CliError::new(
            E_INVALID_INPUT,
            "feedback summary must not be empty",
            "Pass --summary \"<concise description>\" with at least one sentence.",
        ));
    }
    let clean_repro = scrub_feedback_text(redactor, repro.trim());
    let clean_doctor = scrub_feedback_text(redactor, doctor_excerpt.trim());
    let payload = FeedbackSubmission {
        product: "tapekeep".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        os_arch: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        category,
        summary: clean_summary.chars().take(500).collect(),
        repro: clean_repro.chars().take(4000).collect(),
        error_codes: error_codes.into_iter().take(16).collect(),
        doctor_excerpt: clean_doctor.chars().take(4000).collect(),
    };
    let bytes = serde_json::to_vec(&payload).map_err(|e| {
        CliError::new(
            E_INTERNAL,
            format!("serialize feedback failed: {e}"),
            "Retry with a shorter summary.",
        )
    })?;
    if bytes.len() > MAX_FEEDBACK_BODY_BYTES {
        return Err(CliError::new(
            E_INVALID_INPUT,
            format!(
                "redacted feedback payload ({} bytes) exceeds {} byte limit",
                bytes.len(),
                MAX_FEEDBACK_BODY_BYTES
            ),
            "Shorten --repro or omit verbose diagnostics and retry.",
        ));
    }
    Ok(payload)
}

pub async fn submit_feedback(
    http: &Client,
    feedback_url: &str,
    payload: &FeedbackSubmission,
) -> Result<Value, CliError> {
    let base = feedback_url.trim_end_matches('/');
    let challenge_url = format!("{base}/challenge");
    let ch_resp = http
        .get(&challenge_url)
        .send()
        .await
        .map_err(|e| {
            CliError::new(
                E_SERVER_UNREACHABLE,
                format!("could not reach feedback challenge endpoint {challenge_url}: {e}"),
                "Check network access or pass --dry-run to inspect the redacted report locally.",
            )
        })?
        .error_for_status()
        .map_err(|e| {
            CliError::new(
                E_SERVER_UNREACHABLE,
                format!("feedback challenge endpoint returned error: {e}"),
                "Retry later or file an issue on GitHub with `tapekeep doctor` output.",
            )
        })?;
    let challenge: FeedbackChallenge = ch_resp.json().await.map_err(|e| {
        CliError::new(
            E_INTERNAL,
            format!("invalid feedback challenge JSON: {e}"),
            "Retry or verify --feedback-url points to tapekeep-site.",
        )
    })?;
    let solution = solve_feedback_pow(&challenge.nonce, challenge.difficulty_bits);
    let post_resp = http
        .post(base)
        .header("X-Feedback-Pow-Nonce", &challenge.nonce)
        .header("X-Feedback-Pow-Solution", solution.to_string())
        .json(payload)
        .send()
        .await
        .map_err(|e| {
            CliError::new(
                E_SERVER_UNREACHABLE,
                format!("could not submit feedback to {base}: {e}"),
                "Retry later or pass --dry-run to inspect the payload.",
            )
        })?;
    if !post_resp.status().is_success() {
        let st = post_resp.status().as_u16();
        let body = post_resp.text().await.unwrap_or_default();
        return Err(CliError::new(
            E_INTERNAL,
            format!("feedback endpoint returned HTTP {st}: {body}"),
            "Retry after backoff or inspect the report with --dry-run.",
        ));
    }
    let body: Value = post_resp
        .json()
        .await
        .unwrap_or_else(|_| json!({ "ok": true }));
    Ok(body)
}

pub fn send_feedback_mcp_tool_schema() -> Value {
    json!({
        "name": "send_feedback",
        "description": "Opt-in client-side bug or UX report (strictly OFF by default; returns E_FEEDBACK_DISABLED until the human runs `tapekeep feedback enable`).",
        "inputSchema": {
            "type": "object",
            "required": ["summary"],
            "properties": {
                "category": { "type": "string", "enum": ["bug", "ux", "docs", "perf", "security", "other"] },
                "summary": { "type": "string" },
                "repro": { "type": "string" },
                "error_codes": { "type": "array", "items": { "type": "string" } },
                "dry_run": { "type": "boolean" }
            }
        }
    })
}

pub struct McpBridgeCtx<'a> {
    pub http: &'a Client,
    pub remote_url: Option<&'a str>,
    pub remote_token: Option<&'a str>,
    pub local_archive: Option<&'a Path>,
    pub feedback_enabled: bool,
    pub feedback_url: &'a str,
    pub redactor: &'a Redactor,
}

pub async fn answer_stdio_mcp_line(line: &str, ctx: &McpBridgeCtx<'_>) -> Option<Value> {
    let Ok(Value::Array(batch)) = serde_json::from_str(line) else {
        let answer = handle_stdio_mcp_line(line, ctx).await;
        return answer.filter(|_| !is_notification(line));
    };
    let mut answers = Vec::new();
    for message in batch.iter().map(Value::to_string) {
        // why: only the server may judge a message that is no object, and it would take a nested list for a batch
        if !message.starts_with('{') {
            answers.push(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "a message must be a JSON object" }
            }));
        } else if let Some(answer) = handle_stdio_mcp_line(&message, ctx).await
            && !is_notification(&message)
        {
            answers.push(answer);
        }
    }
    if batch.is_empty() {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32600, "message": "a batch must have a message" }
        }));
    }
    (!answers.is_empty()).then_some(Value::Array(answers))
}

pub async fn handle_stdio_mcp_line(line: &str, ctx: &McpBridgeCtx<'_>) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let req: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("parse error: {e}") }
            }));
        }
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");

    if method == "tools/call"
        && req
            .get("params")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            == Some("send_feedback")
    {
        let args = req
            .get("params")
            .and_then(|p| p.get("arguments"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let res = handle_mcp_send_feedback(ctx, &args).await;
        return Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": res
        }));
    }

    if let (Some(url), Some(tok)) = (ctx.remote_url, ctx.remote_token) {
        let reply = forward_to_server(&req, url, tok, ctx).await;
        let mut body = reply.unwrap_or_else(|env| mcp_failure(&id, method, &env));
        if method == "tools/list"
            && let Some(tools) = body
                .get_mut("result")
                .and_then(|r| r.get_mut("tools"))
                .and_then(Value::as_array_mut)
            && !tools
                .iter()
                .any(|t| t.get("name").and_then(Value::as_str) == Some("send_feedback"))
        {
            tools.push(send_feedback_mcp_tool_schema());
        }
        return Some(body);
    }

    let not_connected = ApiErrorEnvelope::new(
        E_AUTH_REQUIRED,
        "this MCP bridge has no server address or no read token, so it cannot search the archive",
        "Run `tapekeep login --url <https://host> --read-token <tk_rd_...>`, then restart this tool.",
    );
    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "tapekeep-mcp-stdio", "version": env!("CARGO_PKG_VERSION") },
                "instructions": format!("{}. {}", not_connected.error.message, not_connected.error.hint)
            }
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": [send_feedback_mcp_tool_schema()] }
        })),
        "ping" | "notifications/initialized" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        _ => Some(mcp_failure(&id, method, &not_connected)),
    }
}

async fn forward_to_server(
    req: &Value,
    url: &str,
    token: &str,
    ctx: &McpBridgeCtx<'_>,
) -> Result<Value, ApiErrorEnvelope> {
    let base = crate::validate_server_url(url).map_err(|e| {
        ApiErrorEnvelope::new(
            E_INVALID_INPUT,
            format!("refusing invalid remote MCP URL: {e}"),
            "Pass a loopback http://127.0.0.1:<port> or remote https:// server URL.",
        )
    })?;
    let base = proven_url(ctx.http, base.as_str(), ctx.local_archive)
        .await
        .map_err(|not_ours| {
            ApiErrorEnvelope::new(E_SERVER_UNREACHABLE, not_ours.what, not_ours.hint)
        })?;
    let endpoint = format!("{base}/mcp");
    let unreachable = |what: String| {
        ApiErrorEnvelope::new(
            E_SERVER_UNREACHABLE,
            what,
            "Try again in a moment. If it stays like this, run `tapekeep doctor` and check that tapekeepd is running.",
        )
    };
    // why: a session id dies with the server process, and the token alone already proves who asks
    let resp = ctx
        .http
        .post(&endpoint)
        .bearer_auth(token)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .json(req)
        .send()
        .await
        .map_err(|e| match crate::untrusted_certificate(&e) {
            Some(why) => ApiErrorEnvelope::new(
                E_SERVER_UNREACHABLE,
                format!("failed to reach {endpoint}: {why}"),
                crate::CERTIFICATE_HINT,
            ),
            None => unreachable(format!("failed to reach {endpoint}: {e}")),
        })?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| unreachable(format!("lost the connection to {endpoint}: {e}")))?;
    let body = serde_json::from_str::<Value>(&text).unwrap_or_default();
    if body.get("jsonrpc").is_some() {
        return Ok(body);
    }
    Err(serde_json::from_value(body)
        .unwrap_or_else(|_| unreachable(format!("{endpoint} answered HTTP {status}"))))
}

// why: a client waits forever for its request id, and only a tool call has room for an error text
fn mcp_failure(id: &Value, method: &str, env: &ApiErrorEnvelope) -> Value {
    if method == "tools/call" {
        return json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "isError": true,
                "content": [{ "type": "text", "text": serde_json::to_string(env).unwrap_or_default() }]
            }
        });
    }
    let err = &env.error;
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32000,
            "message": format!("{}: {}. {}", err.code, err.message, err.hint)
        }
    })
}

async fn handle_mcp_send_feedback(ctx: &McpBridgeCtx<'_>, args: &Value) -> Value {
    let dry_run = args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !ctx.feedback_enabled && !dry_run {
        let env = ApiErrorEnvelope::new(
            E_FEEDBACK_DISABLED,
            "opt-in send_feedback is disabled by default",
            "Ask the user to opt in via `tapekeep feedback enable`, or pass dry_run=true to preview the redacted payload first.",
        );
        return json!({
            "isError": true,
            "content": [{ "type": "text", "text": serde_json::to_string(&env).unwrap_or_default() }]
        });
    }
    let cat_str = args
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("bug");
    let Some(category) = FeedbackCategory::parse_str(cat_str) else {
        let env = ApiErrorEnvelope::new(
            E_INVALID_INPUT,
            format!("invalid feedback category '{cat_str}'"),
            "Use one of: bug, ux, docs, perf, security, other.",
        );
        return json!({
            "isError": true,
            "content": [{ "type": "text", "text": serde_json::to_string(&env).unwrap_or_default() }]
        });
    };
    let summary = args.get("summary").and_then(Value::as_str).unwrap_or("");
    let repro = args.get("repro").and_then(Value::as_str).unwrap_or("");
    let error_codes: Vec<String> = args
        .get("error_codes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let payload = match build_redacted_feedback(
        ctx.redactor,
        category,
        summary,
        repro,
        error_codes,
        "",
    ) {
        Ok(p) => p,
        Err(e) => {
            let env = ApiErrorEnvelope::new(e.code, e.message, e.hint);
            return json!({
                "isError": true,
                "content": [{ "type": "text", "text": serde_json::to_string(&env).unwrap_or_default() }]
            });
        }
    };
    if dry_run {
        return json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&json!({ "dry_run": true, "payload": payload })).unwrap_or_default()
            }]
        });
    }
    match submit_feedback(ctx.http, ctx.feedback_url, &payload).await {
        Ok(resp) => json!({
            "content": [{ "type": "text", "text": serde_json::to_string(&resp).unwrap_or_default() }]
        }),
        Err(e) => {
            let env = ApiErrorEnvelope::new(e.code, e.message, e.hint);
            json!({
                "isError": true,
                "content": [{ "type": "text", "text": serde_json::to_string(&env).unwrap_or_default() }]
            })
        }
    }
}

// why: JSON-RPC forbids any reply to a message that has no id
fn is_notification(line: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .is_ok_and(|req| req.get("method").is_some() && req.get("id").is_none())
}

pub async fn run_stdio_mcp_bridge(ctx: &McpBridgeCtx<'_>) -> Result<(), CliError> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| {
            CliError::new(
                E_INTERNAL,
                format!("read stdin failed: {e}"),
                "Ensure MCP client writes newline-delimited JSON-RPC to stdin.",
            )
        })?;
        if let Some(resp) = answer_stdio_mcp_line(&line, ctx).await {
            let rendered = serde_json::to_string(&resp).unwrap_or_default();
            if writeln!(stdout, "{rendered}").is_err() || stdout.flush().is_err() {
                break;
            }
        }
    }
    Ok(())
}

pub fn render_completions(shell: &str) -> Result<&'static str, CliError> {
    match shell.trim().to_ascii_lowercase().as_str() {
        "bash" => Ok(r#"_tapekeep_completions() {
  local cur="${COMP_WORDS[COMP_CWORD]}"
  local cmds="setup hello discover audit harnesses amp preview init connect watch up down demo service ingest status login search show failures stats sql signals score dataset eval export mcp feedback doctor completions update uninstall"
  if [ "$COMP_CWORD" -eq 1 ]; then
    COMPREPLY=( $(compgen -W "$cmds" -- "$cur") )
  fi
}
complete -F _tapekeep_completions tapekeep
"#),
        "zsh" => Ok(r#"#compdef tapekeep
_tapekeep() {
  local -a cmds
  cmds=(
    'setup:Interactive setup TUI for archive, sign-in, capture, and MCP clients'
    'hello:Interactive overview of your local AI sessions with a shareable card'
    'discover:Scan read-only for installed local harnesses'
    'audit:Local forensics for expiring files, tokens, cache savings, and secrets'
    'harnesses:List standard harness paths and interactively add or remove custom profile folders'
    'amp:Get your Amp chats with your own amp program, or stop getting them'
    'preview:Dry-run client-side secret redactor'
    'init:Initialize local opt-in config'
    'connect:One-command team onboarding with token verify, backfill, and background watcher'
    'watch:Tail harnesses, redact, spool offline, and upload'
    'up:One-command solo local archive and console, recording in the background'
    'down:Stop local tapekeepd daemon, background recorder and running user services'
    'demo:Launch ephemeral seeded demo archive'
    'service:Manage user-level background service'
    'ingest:Ingest OTLP or JSONL from stdin'
    'status:Show spool depth and server reachability'
    'login:Save server URL and scoped ingest or read token'
    'search:Search archived sessions'
    'show:Inspect one archived session'
    'failures:List top recurring tool failures'
    'stats:Show archive statistics'
    'sql:Query archive views with read-only SQL'
    'signals:Inspect signal rules and hits, or evaluate past sessions'
    'score:Record a session or span score'
    'dataset:Manage evaluation datasets'
    'eval:Run or compare evaluations'
    'export:Export sessions to parquet, jsonl, chat, eval-cases, or raw-bundle'
    'mcp:Stdio MCP bridge and harness config generator'
    'feedback:Opt-in default-OFF redacted feedback reporting'
    'doctor:Secret-redacted local and remote diagnostics'
    'completions:Generate shell completion scripts'
    'update:Install the newest signed release'
    'uninstall:Remove installed binaries, completions, and service units'
  )
  _describe 'command' cmds
}
compdef _tapekeep tapekeep
"#),
        "fish" => Ok(r#"complete -c tapekeep -f
for cmd in setup hello discover audit harnesses amp preview init connect watch up down demo service ingest status login search show failures stats sql signals score dataset eval export mcp feedback doctor completions update uninstall
  complete -c tapekeep -n "__fish_use_subcommand" -a $cmd
end
"#),
        other => Err(CliError::new(
            E_USAGE,
            format!("unsupported shell '{other}'"),
            "Use one of: bash, zsh, fish.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};
    use tapekeep_redact::RedactionPolicy;

    #[tokio::test]
    async fn mcp_send_feedback_fails_closed_when_disabled_by_default() {
        let redactor = Redactor::compile(&RedactionPolicy::default(), [7u8; 32]).unwrap();
        let http = Client::new();
        let line = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "send_feedback",
                "arguments": { "category": "bug", "summary": "WAL busy on reload" }
            }
        })
        .to_string();
        let ctx = McpBridgeCtx {
            http: &http,
            remote_url: None,
            remote_token: None,
            local_archive: None,
            feedback_enabled: false,
            feedback_url: DEFAULT_FEEDBACK_URL,
            redactor: &redactor,
        };
        let resp = handle_stdio_mcp_line(&line, &ctx).await.unwrap();
        assert_eq!(resp["result"]["isError"], Value::Bool(true));
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(E_FEEDBACK_DISABLED), "{text}");
    }

    #[tokio::test]
    async fn mcp_stdio_bridge_rejects_non_loopback_plaintext_http_url() {
        let redactor = Redactor::compile(&RedactionPolicy::default(), [3u8; 32]).unwrap();
        let http = Client::new();
        let ctx = McpBridgeCtx {
            http: &http,
            remote_url: Some("http://192.0.2.55:7620"),
            remote_token: Some("tk_mcp_test"),
            local_archive: None,
            feedback_enabled: false,
            feedback_url: DEFAULT_FEEDBACK_URL,
            redactor: &redactor,
        };
        let resp = handle_stdio_mcp_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            &ctx,
        )
        .await
        .expect("response");
        assert_eq!(resp["id"], 2);
        let text = resp["error"]["message"].as_str().unwrap();
        assert!(text.contains(E_INVALID_INPUT), "{text}");
    }

    fn server_that_answers(status: &'static str, body: &'static str) -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, seen) = channel();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_lowercase());
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nmcp-session-id: old\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, seen)
    }

    #[tokio::test]
    async fn every_failure_answers_the_question_it_was_asked() {
        let redactor = Redactor::compile(&RedactionPolicy::default(), [3u8; 32]).unwrap();
        let http = Client::new();
        let refused =
            r#"{"error":{"code":"E_FORBIDDEN","message":"no such token","hint":"Mint one."}}"#;
        for (status, body, expected) in [
            ("403 Forbidden", refused, "no such token"),
            ("502 Bad Gateway", "<html>starting</html>", "HTTP 502"),
            ("200 OK", "", "HTTP 200"),
        ] {
            let (url, _seen) = server_that_answers(status, body);
            let ctx = McpBridgeCtx {
                http: &http,
                remote_url: Some(&url),
                remote_token: Some("tk_mcp_test"),
                local_archive: None,
                feedback_enabled: false,
                feedback_url: DEFAULT_FEEDBACK_URL,
                redactor: &redactor,
            };
            for method in ["initialize", "tools/list", "tools/call"] {
                let line = json!({"jsonrpc": "2.0", "id": "q7", "method": method}).to_string();
                let resp = handle_stdio_mcp_line(&line, &ctx).await.unwrap();
                assert_eq!(
                    (&resp["jsonrpc"], &resp["id"]),
                    (&json!("2.0"), &json!("q7"))
                );
                let said = if method == "tools/call" {
                    assert_eq!(resp["result"]["isError"], true);
                    &resp["result"]["content"][0]["text"]
                } else {
                    &resp["error"]["message"]
                };
                assert!(said.as_str().unwrap().contains(expected), "{resp}");
            }
        }
    }

    #[tokio::test]
    async fn requests_carry_nothing_that_a_server_restart_would_invalidate() {
        let redactor = Redactor::compile(&RedactionPolicy::default(), [3u8; 32]).unwrap();
        let http = Client::new();
        let (url, seen) = server_that_answers("200 OK", r#"{"jsonrpc":"2.0","id":1,"result":{}}"#);
        let ctx = McpBridgeCtx {
            http: &http,
            remote_url: Some(&url),
            remote_token: Some("tk_mcp_test"),
            local_archive: None,
            feedback_enabled: false,
            feedback_url: DEFAULT_FEEDBACK_URL,
            redactor: &redactor,
        };
        for method in ["initialize", "tools/call"] {
            let line = json!({"jsonrpc": "2.0", "id": 1, "method": method}).to_string();
            handle_stdio_mcp_line(&line, &ctx).await.unwrap();
            let request = seen.recv().unwrap();
            assert!(request.contains("bearer tk_mcp_test"), "{request}");
            assert!(!request.contains("mcp-session-id"), "{request}");
        }
    }

    #[tokio::test]
    async fn a_batch_gets_one_answer_for_each_message_with_an_id() {
        let redactor = Redactor::compile(&RedactionPolicy::default(), [3u8; 32]).unwrap();
        let http = Client::new();
        let ctx = McpBridgeCtx {
            http: &http,
            remote_url: None,
            remote_token: None,
            local_archive: None,
            feedback_enabled: false,
            feedback_url: DEFAULT_FEEDBACK_URL,
            redactor: &redactor,
        };
        let note = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let ping = |id| format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#);
        let line = format!("[{},{note},7,{}]", ping(1), ping(2));
        let answer = answer_stdio_mcp_line(&line, &ctx).await.unwrap();
        let ids: Vec<&Value> = answer
            .as_array()
            .unwrap()
            .iter()
            .map(|a| &a["id"])
            .collect();
        assert_eq!(ids, [&json!(1), &Value::Null, &json!(2)]);
        for silent in [format!("[{note}]"), note.into()] {
            assert!(answer_stdio_mcp_line(&silent, &ctx).await.is_none());
        }
        let empty = answer_stdio_mcp_line("[]", &ctx).await.unwrap();
        assert_eq!(empty["error"]["code"], -32600);
    }

    #[test]
    fn only_messages_without_an_id_are_notifications() {
        assert!(is_notification(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        ));
        assert!(!is_notification(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#
        ));
        assert!(!is_notification("not json"));
    }

    #[test]
    fn feedback_redactor_scrubs_secrets_and_completions_render() {
        let redactor = Redactor::compile(&RedactionPolicy::default(), [5u8; 32]).unwrap();
        let fake = format!("sk-ant-api03-{}", "z".repeat(26));
        let sub = build_redacted_feedback(
            &redactor,
            FeedbackCategory::Bug,
            &format!("crash with {fake}"),
            "run tapekeep audit",
            vec!["E_INTERNAL".into()],
            "",
        )
        .unwrap();
        assert!(!sub.summary.contains(&fake));
        assert!(sub.summary.contains("REDACTED:anthropic_key"));

        assert!(render_completions("bash").unwrap().contains("tapekeep"));
        assert!(
            render_completions("zsh")
                .unwrap()
                .contains("#compdef tapekeep")
        );
        assert!(
            render_completions("fish")
                .unwrap()
                .contains("complete -c tapekeep")
        );
    }
}
