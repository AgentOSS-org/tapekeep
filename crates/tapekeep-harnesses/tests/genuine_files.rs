#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::Connection;
use tapekeep_harnesses::{DiscoveryConfig, PollOutput, adapter_for};
use tapekeep_schema::{EventKind, HarnessKind};

// why: `DiscoveryConfig::from_env` would look through the real folders of whoever runs the tests
fn nothing_but(home: &Path) -> DiscoveryConfig {
    DiscoveryConfig {
        home_dir: home.into(),
        claude_config_dir: None,
        codex_home: None,
        cursor_user_dir: None,
        vscode_user_dir: None,
        cline_sessions_dir: None,
        opencode_data_dir: None,
        kilo_data_dir: None,
        gemini_dir: None,
        pi_agent_dir: None,
        amp_data_dir: None,
        goose_data_dir: None,
        windsurf_dir: None,
        workspace_roots: vec![],
        extra_harness_dirs: BTreeMap::new(),
    }
}

fn read(harness: HarnessKind, db: &str, sql: &str) -> PollOutput {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("proj");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::write(
        project.join(".git/config"),
        "[remote \"origin\"]\n\turl = git@github.com:acme/alpha.git\n",
    )
    .unwrap();
    let data = home.path().join("data");
    let path = data.join(db);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    Connection::open(&path)
        .unwrap()
        .execute_batch(&sql.replace(
            "/home/tester/proj",
            &project.to_str().unwrap().replace('\\', "/"),
        ))
        .unwrap();
    let mut cfg = nothing_but(home.path());
    cfg.opencode_data_dir = Some(data.clone());
    cfg.kilo_data_dir = Some(data.clone());
    cfg.goose_data_dir = Some(data);
    let adapter = adapter_for(harness).unwrap();
    let sources = adapter.discover(&cfg);
    assert_eq!(sources.len(), 1);
    assert_eq!((sources[0].harness, &sources[0].path), (harness, &path));
    adapter.poll_incremental("team", &sources[0], None).unwrap()
}

fn story(out: &PollOutput) -> Vec<String> {
    let mut events: Vec<_> = out.events.iter().collect();
    events.sort_by_key(|e| e.seq_num);
    let is_shown = |k| k != EventKind::Meta && k != EventKind::Usage;
    events
        .iter()
        .filter(|e| is_shown(e.event_kind))
        .map(|e| {
            let text = e.text_body.trim_matches('"').replace('\n', " ");
            let text: String = text.chars().take(24).collect();
            let exit = e.tool_call.as_ref().and_then(|t| t.exit_code);
            let exit = exit.map(|c| format!(" exit {c}")).unwrap_or_default();
            format!("{:?}{exit}: {}", e.event_kind, text.trim())
        })
        .collect()
}

fn tokens(out: &PollOutput) -> [i64; 3] {
    let used = out.events.iter().filter_map(|e| e.usage.as_ref());
    used.fold([0; 3], |[i, o, c], u| {
        [
            i + u.input_tokens,
            o + u.output_tokens,
            c + u.cache_read_tokens,
        ]
    })
}

fn assert_session(out: &PollOutput, title: Option<&str>, start_ms: i64) {
    assert_eq!(out.sessions.len(), 1);
    let ses = &out.sessions[0];
    assert_eq!(ses.title.as_deref(), title);
    assert_eq!(ses.primary_model.as_deref(), Some("mock"));
    assert_eq!(ses.repo_slug.as_deref(), Some("github.com/acme/alpha"));
    assert_eq!(ses.started_at.timestamp_millis(), start_ms);
}

fn expected(shell: &str, read_field: &str) -> Vec<String> {
    let call = |text: String| format!("ToolCall: {}", text.chars().take(24).collect::<String>());
    [
        "UserMsg: first platypus-prompt tu".into(),
        "AssistantMsg: Let me look.".into(),
        call(format!(r#"{shell}({{"command":"echo platypus-output"#)),
        "ToolResult exit 0: platypus-output".into(),
        "AssistantMsg: First reply: wombat0 wom".into(),
        "UserMsg: second platypus-prompt g".into(),
        "AssistantMsg: Now one that fails.".into(),
        call(format!(r#"{shell}({{"command":"echo broken-output"#)),
        "Error exit 3: broken-output ls: cannot".into(),
        "AssistantMsg: And a missing file.".into(),
        call(format!(r#"read({{"{read_field}":"/no/such/wombat.txt"#)),
        "Error: File not found: /no/such".into(),
        "AssistantMsg: Second reply: wombat0 wo".into(),
    ]
    .into()
}

#[test]
fn opencode_1_19_6() {
    let sql = include_str!("fixtures/opencode-1.19.6.sql");
    let out = read(HarnessKind::OpenCode, "opencode.db", sql);
    assert_eq!(story(&out), expected("bash", "filePath"));
    assert_eq!(tokens(&out), [4520, 120, 500]);
    assert_session(&out, Some("Canned title"), 1_797_955_429_583);
}

#[test]
fn opencode_2_6_6() {
    let sql = include_str!("fixtures/opencode-2.6.6.sql");
    let out = read(HarnessKind::OpenCode, "opencode.db", sql);
    assert_eq!(story(&out), expected("shell", "path"));
    assert_eq!(tokens(&out), [4520, 120, 500]);
    assert_session(&out, Some("Canned title"), 1_797_955_427_676);
}

#[test]
fn kilo_7_10_0() {
    let sql = include_str!("fixtures/kilo-7.10.0.sql");
    let out = read(HarnessKind::Cline, "kilo.db", sql);
    assert_eq!(story(&out), expected("bash", "filePath"));
    assert_eq!(tokens(&out), [4515, 115, 500]);
    assert_session(&out, None, 1_797_955_439_524);
}

#[test]
fn goose_1_64_0() {
    let sql = include_str!("fixtures/goose-1.64.0.sql");
    let out = read(HarnessKind::Goose, "sessions/sessions.db", sql);
    let mut want = expected("shell", "");
    // why: Goose has no tool that only reads a file
    want.drain(9..12);
    assert_eq!(story(&out), want);
    assert_eq!(tokens(&out), [3610, 90, 400]);
    assert_session(&out, Some("probe"), 1_797_955_422_000);
}

#[test]
fn gemini_cli_0_74_1_read_after_every_line() {
    let home = tempfile::tempdir().unwrap();
    let chats = home.path().join("tmp/proj/chats");
    std::fs::create_dir_all(&chats).unwrap();
    let path = chats.join("session-2026-12-22T16-14-4d5462e2.jsonl");
    let whole = include_str!("fixtures/gemini-cli-0.74.1.jsonl");
    std::fs::write(&path, whole).unwrap();
    let mut cfg = nothing_but(home.path());
    cfg.gemini_dir = Some(home.path().into());
    let adapter = adapter_for(HarnessKind::GeminiCli).unwrap();
    let sources = adapter.discover(&cfg);
    let source = &sources[0];
    assert_eq!(source.path, path);

    let mut pieces = PollOutput::default();
    let mut position = None;
    let mut written = String::new();
    let mut read = |text: &str, is_quiet: bool| {
        std::fs::write(&path, text).unwrap();
        if is_quiet {
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
            file.set_modified(hour_ago).unwrap();
        }
        let out = adapter.poll_incremental("team", source, position.as_ref());
        let out = out.unwrap();
        position = out.next_checkpoint.or(position.take());
        pieces.events.extend(out.events);
    };
    for line in whole.split_inclusive('\n') {
        written.push_str(line);
        read(&written, false);
    }
    read(whole, true);
    let once = adapter.poll_incremental("team", source, None).unwrap();
    assert_eq!(pieces.events.len(), once.events.len());
    for (a, b) in pieces.events.iter().zip(&once.events) {
        assert_eq!((&a.event_uid, a.seq_num), (&b.event_uid, b.seq_num));
        assert_eq!((&a.text_body, &a.usage), (&b.text_body, &b.usage));
    }
    assert_eq!(
        story(&once),
        [
            "UserMsg: Probe one: which files a",
            "AssistantMsg: Step 1 for one: let me l",
            r#"ToolCall: run_shell_command({"comm"#,
            "ToolResult: <untrusted_context> Outp",
            r#"ToolCall: run_shell_command({"comm"#,
            "Error exit 2: <untrusted_context> Outp",
            "AssistantMsg: Answer to prompt one: ✓",
            "UserMsg: Probe two: and now? Deta",
            "AssistantMsg: Step 1 for two: let me l",
            r#"ToolCall: run_shell_command({"comm"#,
            "ToolResult: <untrusted_context> Outp",
            r#"ToolCall: run_shell_command({"comm"#,
            "Error exit 2: <untrusted_context> Outp",
            "AssistantMsg: Answer to prompt two: ✓",
        ]
    );
    assert_eq!(tokens(&once), [6147, 141, 1821]);
}
