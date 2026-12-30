use std::path::PathBuf;

use rusqlite::types::Value;
use rusqlite::{Connection, params_from_iter};
use tapekeep_harnesses::PollOutput;
use tapekeep_schema::HarnessKind;
use tempfile::TempDir;

use crate::{read_all, source};

const CURSOR_TABLES: &str = "
    CREATE TABLE cursorDiskKV (key TEXT, value BLOB);
    CREATE TABLE ItemTable (key TEXT, value BLOB);
    CREATE TABLE composerHeaders (composerId TEXT, value TEXT);";

// why: the columns of Goose 1.64.0, but without its rules, so a damaged file with empty or wrong values is covered too
const GOOSE_TABLES: &str = "
    CREATE TABLE sessions (id, name, description, working_dir, created_at, updated_at,
        accumulated_input_tokens, accumulated_output_tokens, accumulated_cache_read_tokens,
        accumulated_cache_write_tokens, model_config_json, parent_session_id);
    CREATE TABLE messages (id INTEGER PRIMARY KEY, message_id, session_id, role, content_json,
        created_timestamp, metadata_json);
    CREATE TABLE usage_ledger (id INTEGER PRIMARY KEY, session_id, created_timestamp, model,
        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_source);";

// why: columns of OpenCode without strict constraints so damaged or empty values are covered too
const OPENCODE_TABLES: &str = "
    CREATE TABLE session (id, project_id, parent_id, slug, directory, title, version,
        time_created, time_updated);
    CREATE TABLE message (id, session_id, time_created, time_updated, data);
    CREATE TABLE part (id, message_id, session_id, time_created, time_updated, data);
    CREATE TABLE session_message (id, session_id, type, seq, time_created, time_updated, data);";

const GROK_TABLES: &str = "
    CREATE TABLE ItemTable (key TEXT, value BLOB);
    CREATE TABLE cursorDiskKV (key TEXT, value BLOB);";

struct Database {
    conn: Connection,
    path: PathBuf,
    tables: &'static [&'static str],
    _folder: TempDir,
}

impl Database {
    fn new(name: &str, create: &str, tables: &'static [&'static str]) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;")
            .unwrap();
        conn.execute_batch(create).unwrap();
        Self {
            conn,
            path,
            tables,
            _folder: folder,
        }
    }

    fn fill(&self, rows: impl Iterator<Item = (&'static str, Vec<Value>)>) {
        self.conn.execute_batch("BEGIN").unwrap();
        for table in self.tables {
            self.conn
                .execute(&format!("DELETE FROM {table}"), [])
                .unwrap();
        }
        for (insert, values) in rows {
            let mut stmt = self.conn.prepare_cached(insert).unwrap();
            stmt.execute(params_from_iter(values)).unwrap();
        }
        self.conn.execute_batch("COMMIT").unwrap();
    }

    // why: the second read starts from what the first one saved
    fn read_twice(&self, harness: HarnessKind) {
        let source = source(harness, self.path.clone());
        let first = read_all(&source, PollOutput::default());
        read_all(&source, first);
    }
}

fn value(text: &str) -> Value {
    match text.parse() {
        Ok(number) => Value::Integer(number),
        Err(_) if text.is_empty() => Value::Null,
        Err(_) => Value::Text(text.into()),
    }
}

fn columns(line: &str, count: usize) -> Vec<Value> {
    let given = line.split('\t').map(value);
    given
        .chain(std::iter::repeat(Value::Null))
        .take(count)
        .collect()
}

thread_local! {
    static CURSOR: Database = Database::new(
        "globalStorage/state.vscdb",
        CURSOR_TABLES,
        &["cursorDiskKV", "ItemTable", "composerHeaders"],
    );
    static GOOSE: Database = Database::new(
        "sessions.db",
        GOOSE_TABLES,
        &["sessions", "messages", "usage_ledger"],
    );
    static OPENCODE: Database = Database::new(
        "opencode.db",
        OPENCODE_TABLES,
        &["session", "message", "part", "session_message"],
    );
    static GROK: Database = {
        let db = Database::new(
            "grok/agent-host/sessions/s1/session.sqlite",
            GROK_TABLES,
            &["ItemTable", "cursorDiskKV"],
        );
        // why: Grok reads meta.json beside session.sqlite before reading the database
        let meta = db.path.with_file_name("meta.json");
        let _ = std::fs::write(&meta, r#"{"title":"fuzz","createdAtMs":1766300000000}"#);
        db
    };
}

// why: a line is `key<tab>value`; without a tab it is a whole message, so the shared samples work here too
pub fn cursor(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let rows = text.lines().enumerate().map(|(n, line)| {
        let (key, value) = match line.split_once('\t') {
            Some((key, value)) => (key.to_string(), value),
            None => (format!("bubbleId:c1:b{n}"), line),
        };
        let (insert, key) = if let Some(key) = key.strip_prefix("ItemTable/") {
            ("INSERT INTO ItemTable VALUES (?1, ?2)", key.to_string())
        } else if let Some(id) = key.strip_prefix("composerHeaders/") {
            (
                "INSERT INTO composerHeaders VALUES (?1, ?2)",
                id.to_string(),
            )
        } else {
            ("INSERT INTO cursorDiskKV VALUES (?1, ?2)", key)
        };
        (insert, vec![Value::Text(key), Value::Text(value.into())])
    });
    CURSOR.with(|db| {
        db.fill(rows);
        db.read_twice(HarnessKind::Cursor);
    });
}

// why: `s`, `m` and `u` with a tab start a session, message or usage row; any other line is a message's content
pub fn goose(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let rows = text.lines().map(|line| {
        if let Some(rest) = line.strip_prefix("s\t") {
            let insert =
                "INSERT INTO sessions VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)";
            (insert, columns(rest, 12))
        } else if let Some(rest) = line.strip_prefix("m\t") {
            let insert = "INSERT INTO messages VALUES (NULL, ?1, ?2, ?3, ?4, ?5, ?6)";
            (insert, columns(rest, 6))
        } else if let Some(rest) = line.strip_prefix("u\t") {
            let insert = "INSERT INTO usage_ledger VALUES (NULL, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";
            (insert, columns(rest, 8))
        } else {
            let insert =
                "INSERT INTO messages VALUES (NULL, NULL, 's1', 'assistant', ?1, 1766300000, ?1)";
            (insert, vec![Value::Text(line.into())])
        }
    });
    GOOSE.with(|db| {
        db.fill(rows);
        db.read_twice(HarnessKind::Goose);
    });
}

// why: `s`, `m`, `p`, `sm` with a tab start a row; any other line becomes a message and part under session `s1`
pub fn opencode(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let mut rows: Vec<(&'static str, Vec<Value>)> = vec![(
        "INSERT INTO session VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        vec![
            Value::Text("s1".into()),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Text("/tmp/fuzz".into()),
            Value::Text("fuzz".into()),
            Value::Null,
            Value::Integer(1_766_300_000_000),
            Value::Integer(1_766_300_001_000),
        ],
    )];
    for (n, line) in text.lines().enumerate() {
        if let Some(rest) = line.strip_prefix("s\t") {
            rows.push((
                "INSERT INTO session VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                columns(rest, 9),
            ));
        } else if let Some(rest) = line.strip_prefix("m\t") {
            rows.push((
                "INSERT INTO message VALUES (?1, ?2, ?3, ?4, ?5)",
                columns(rest, 5),
            ));
        } else if let Some(rest) = line.strip_prefix("p\t") {
            rows.push((
                "INSERT INTO part VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                columns(rest, 6),
            ));
        } else if let Some(rest) = line.strip_prefix("sm\t") {
            rows.push((
                "INSERT INTO session_message VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                columns(rest, 7),
            ));
        } else {
            let id = format!("m{n}");
            rows.push((
                "INSERT INTO message VALUES (?1, 's1', 1766300000000, 1766300001000, ?2)",
                vec![Value::Text(id.clone()), Value::Text(line.into())],
            ));
            rows.push((
                "INSERT INTO part VALUES (?1, ?2, 's1', 1766300000000, 1766300001000, ?3)",
                vec![
                    Value::Text(format!("p{n}")),
                    Value::Text(id),
                    Value::Text(line.into()),
                ],
            ));
        }
    }
    OPENCODE.with(|db| {
        db.fill(rows.into_iter());
        db.read_twice(HarnessKind::OpenCode);
    });
}

// why: supports both `ItemTable/<key><tab><json>` rows and raw protobuf bytes stored directly as the root blob
pub fn grok(data: &[u8]) {
    const ROOT_HEX: &str = "0000000000000000000000000000000000000000000000000000000000000000";
    let text = String::from_utf8_lossy(data);
    let mut has_manifest = false;
    let mut rows: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for line in text.lines() {
        let Some((key, val)) = line.split_once('\t') else {
            continue;
        };
        if let Some(item_key) = key.strip_prefix("ItemTable/") {
            if item_key == "agentHost:sessionManifest" {
                has_manifest = true;
            }
            rows.push((
                "INSERT INTO ItemTable VALUES (?1, ?2)",
                vec![Value::Text(item_key.into()), Value::Text(val.into())],
            ));
        } else {
            rows.push((
                "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
                vec![
                    Value::Text(format!("agentKv:blob:{key}")),
                    Value::Blob(val.as_bytes().to_vec()),
                ],
            ));
        }
    }
    if !has_manifest {
        rows.push((
            "INSERT INTO ItemTable VALUES ('agentHost:sessionManifest', ?1)",
            vec![Value::Text(format!(
                r#"{{"latestRootBlobIdHex":"{ROOT_HEX}"}}"#
            ))],
        ));
        rows.push((
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            vec![
                Value::Text(format!("agentKv:blob:{ROOT_HEX}")),
                Value::Blob(data.to_vec()),
            ],
        ));
    }
    GROK.with(|db| {
        db.fill(rows.into_iter());
        db.read_twice(HarnessKind::Grok);
    });
}
