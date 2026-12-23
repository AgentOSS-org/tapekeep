use std::convert::Infallible;
use std::fs::File;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use axum::Router;
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, FromRequestParts, Query, Request};
use axum::http::request::Parts;
use axum::middleware::{Next, from_fn};
use axum::serve::IncomingStream;
use serde::Deserialize;
use tapekeep_schema::own_server::{MAX_NONCE_CHARS, SERVICE_VARIABLE, ServerFile, lock};
use tokio::net::TcpListener;

const LOCK_TRIES: u32 = 40;
const LOCK_WAIT: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub struct OnlyServer {
    db: PathBuf,
    file: Option<Arc<ServerFile>>,
    _lock: Option<File>,
}

impl OnlyServer {
    pub async fn of(db: &Path) -> Result<Self> {
        let mut held = lock(db);
        // why: a command that asks whether a server is running holds the lock for a moment
        for _ in 0..LOCK_TRIES {
            if !matches!(held, Ok(None)) {
                break;
            }
            tokio::time::sleep(LOCK_WAIT).await;
            held = lock(db);
        }
        let lock = match held {
            Ok(Some(lock)) => {
                // why: a killed server leaves its file, and asking its old address takes seconds on Windows
                if let Some(old) = ServerFile::read(db) {
                    old.remove(db);
                }
                Some(lock)
            }
            Ok(None) => {
                let which = ServerFile::read(db).map_or_else(String::new, |file| {
                    format!(" (process {}, http://{})", file.pid, file.address)
                });
                bail!(
                    "the archive {} already has a running server{which}. Stop that one first.",
                    db.display()
                );
            }
            Err(e) => {
                eprintln!("tapekeepd: could not lock the archive for one server: {e}");
                None
            }
        };
        Ok(Self {
            db: db.to_path_buf(),
            file: None,
            _lock: lock,
        })
    }

    pub fn listens_on(&mut self, address: SocketAddr) {
        let is_service = std::env::var_os(SERVICE_VARIABLE).is_some();
        match ServerFile::write(&self.db, address, is_service) {
            Ok(file) => self.file = Some(Arc::new(file)),
            Err(e) => eprintln!(
                "tapekeepd: could not write {}, so `tapekeep` on this computer cannot recognize this server: {e}. Is somebody else's file or a folder in the way?",
                ServerFile::path(&self.db).unwrap_or_default().display()
            ),
        }
    }

    pub fn prove_in(&self, router: Router) -> Router {
        prove_in(router, self.file.clone())
    }
}

impl Drop for OnlyServer {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            file.remove(&self.db);
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Connection {
    peer: SocketAddr,
    local: Option<SocketAddr>,
}

impl Connected<IncomingStream<'_, TcpListener>> for Connection {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Self {
            peer: *stream.remote_addr(),
            local: stream.io().local_addr().ok(),
        }
    }
}

#[derive(Clone)]
struct Prover {
    file: Arc<ServerFile>,
    asked_at: SocketAddr,
}

pub fn prove_in(router: Router, file: Option<Arc<ServerFile>>) -> Router {
    router.layer(from_fn(
        move |ConnectInfo(connection): ConnectInfo<Connection>,
              mut request: Request,
              next: Next| {
            let extensions = request.extensions_mut();
            extensions.insert(ConnectInfo(connection.peer));
            if let (Some(file), Some(asked_at)) = (file.clone(), connection.local) {
                extensions.insert(Prover { file, asked_at });
            }
            next.run(request)
        },
    ))
}

#[derive(Deserialize)]
struct Question {
    nonce: String,
}

pub(crate) struct Proof(pub Option<String>);

impl<S: Send + Sync> FromRequestParts<S> for Proof {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Infallible> {
        let question = Query::<Question>::try_from_uri(&parts.uri);
        let nonce = question.ok().map(|question| question.0.nonce);
        let prover = parts.extensions.get::<Prover>();
        Ok(Self(
            nonce
                .filter(|nonce| nonce.len() <= MAX_NONCE_CHARS)
                .zip(prover)
                .map(|(nonce, prover)| prover.file.prove(&nonce, prover.asked_at)),
        ))
    }
}
