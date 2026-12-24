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
