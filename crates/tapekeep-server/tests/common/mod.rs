// why: every test file compiles its own copy of this one and uses only part of it
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;

use tapekeep_schema::new_ulid;
use tapekeep_store::{ArchiveStore, PostgresStore, SqliteStore};
use tempfile::TempDir;
use tokio_postgres::NoTls;

pub enum Database {
    Sqlite(PathBuf),
    Postgres(String),
}

pub struct TestArchive {
    pub store: Arc<dyn ArchiveStore>,
    pub database: Database,
    pub dir: TempDir,
}

pub async fn run_on_postgres(url: &str, sql: &[&str]) {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.unwrap();
    let connection = tokio::spawn(connection);
    for one in sql {
        client.batch_execute(one).await.unwrap();
    }
    drop(client);
    connection.await.unwrap().unwrap();
}

// why: each test counts what its archive holds, so on Postgres each gets a database of its own
pub async fn empty_archive() -> TestArchive {
    let dir = tempfile::tempdir().unwrap();
    let Ok(url) = std::env::var("TAPEKEEP_TEST_POSTGRES_URL") else {
        eprintln!("NOT CHECKED on PostgreSQL: TAPEKEEP_TEST_POSTGRES_URL is not set");
        let path = dir.path().join("server.db");
        return TestArchive {
            store: Arc::new(SqliteStore::open(&path).unwrap()),
            database: Database::Sqlite(path),
            dir,
        };
    };
    let server = url
        .strip_suffix("/postgres")
        .expect("TAPEKEEP_TEST_POSTGRES_URL must end in /postgres");
    let name = format!("server_test_{}", new_ulid().to_ascii_lowercase());
    run_on_postgres(&url, &[&format!("CREATE DATABASE {name}")]).await;
    let own = format!("{server}/{name}");
    TestArchive {
        store: Arc::new(PostgresStore::connect(&own).await.unwrap()),
        database: Database::Postgres(own),
        dir,
    }
}
