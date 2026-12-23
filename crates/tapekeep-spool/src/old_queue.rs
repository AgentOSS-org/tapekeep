use std::fs;
use std::path::Path;

use rusqlite::params;
use tapekeep_schema::MAX_BATCH_BYTES;

use crate::SpoolError;
use crate::pieces::cut;
use crate::queue::{Queue, Row, unpack};

// why: previews before 1.0.0 kept each upload in its own file, and lost files whose log had already been read
pub(crate) fn adopt(queue: &mut Queue) -> Result<(), SpoolError> {
    let exists: bool = queue.conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'spool_queue')",
        [],
        |r| r.get(0),
    )?;
    let dir = queue.state_dir.join("spool");
    if !exists {
        remove_files(&dir);
        return Ok(());
    }
    let usable: Vec<(String, String)> = {
        let mut stmt = queue.conn.prepare(
            "SELECT chunk_id, file_name FROM spool_queue WHERE uncompressed_bytes <= ?1",
        )?;
        let rows = stmt.query_map(params![MAX_BATCH_BYTES as i64], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    for (chunk_id, file_name) in usable {
        let Ok(payload) = fs::read(dir.join(&file_name)) else {
            continue;
        };
        let Ok(rows) = repack(&payload) else {
            continue;
        };
        let tx = queue.write()?;
        for row in &rows {
            row.insert(&tx, "an earlier version's queue", "")?;
        }
        tx.execute(
            "DELETE FROM spool_queue WHERE chunk_id = ?1",
            params![chunk_id],
        )?;
        tx.commit()?;
    }
    let tx = queue.write()?;
    tx.execute(
        "DELETE FROM source_checkpoints WHERE EXISTS (SELECT 1 FROM spool_queue)",
        [],
    )?;
    tx.execute("DROP TABLE spool_queue", [])?;
    tx.commit()?;
    remove_files(&dir);
    let _ = queue
        .conn
        .execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;");
    Ok(())
}

fn repack(payload: &[u8]) -> Result<Vec<Row>, SpoolError> {
    cut(unpack(payload)?)?.iter().map(Row::pack).collect()
}

fn remove_files(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for path in entries.flatten().map(|e| e.path()) {
            let name = path.to_string_lossy();
            if name.ends_with(".zst") || name.ends_with(".zst.tmp") {
                let _ = fs::remove_file(&path);
            }
        }
    }
    let _ = fs::remove_dir(dir);
}
