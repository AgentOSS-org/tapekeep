use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::time::Duration;

use tapekeep_schema::own_server::{Life, ServerFile, StartedBy, life, random_hex};

use crate::local_server::UP;
use crate::{Client, HttpResponse, Url};

const PROOF_WAIT: Duration = Duration::from_secs(5);
const MAX_HEALTH_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OwnServer {
    pub pid: u32,
    pub address: SocketAddr,
    pub started_by: StartedBy,
}

impl OwnServer {
    pub fn is_on(&self, port: u16) -> bool {
        self.address == SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    }
}

// why: any program can answer like Tapekeep, but only the archive's own server knows the key beside it
pub(crate) async fn own_server(http: &Client, db: &Path) -> Option<OwnServer> {
    running_program(http, db).await.map(|(own, _)| own)
}

pub(crate) async fn running_program(http: &Client, db: &Path) -> Option<(OwnServer, String)> {
    // why: Windows needs two seconds to find that nothing listens on a port, and the lock says so at once
    if life(db) == Life::Stopped {
        return None;
    }
    let file = ServerFile::read(db)?;
    let address = file.reachable_at();
    let nonce = random_hex().ok()?;
    let asked = http.get(format!("http://{address}/healthz?nonce={nonce}"));
    let answer = asked.timeout(PROOF_WAIT).send().await.ok()?;
    let health = read_health(answer).await?;
    if !file.is_proven_by(health.get("proof")?.as_str()?, &nonce) {
        return None;
    }
    let own = OwnServer {
        pid: file.pid,
        address,
        started_by: file.started_by,
    };
    let program = health["binary_sha256"].as_str().unwrap_or_default();
    Some((own, program.to_string()))
}

// why: a stranger on our port can answer without end
pub(crate) async fn read_health(mut answer: HttpResponse) -> Option<serde_json::Value> {
    let mut body = Vec::new();
    while let Some(part) = answer.chunk().await.ok()? {
        body.extend_from_slice(&part);
        if body.len() > MAX_HEALTH_BYTES {
            return None;
        }
    }
    serde_json::from_slice(&body).ok()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NotOurs {
    pub what: String,
    pub hint: String,
}

// why: every command that sends the archive's token takes the address from here, so none can skip the check
pub(crate) async fn proven_url(
    http: &Client,
    saved_url: &str,
    archive: Option<&Path>,
) -> Result<String, NotOurs> {
    let Some(db) = archive else {
        return Ok(saved_url.trim_end_matches('/').to_string());
    };
    let saved = Url::parse(saved_url)
        .ok()
        .and_then(|url| url.port_or_known_default());
    let port = saved.map_or_else(|| "?".into(), |port| port.to_string());
    match own_server(http, db).await {
        Some(own) if Some(own.address.port()) == saved => Ok(format!("http://{}", own.address)),
        Some(own) => Err(NotOurs {
            what: format!(
                "your archive's server runs at http://{}, but the saved port is {port}",
                own.address
            ),
            hint: format!("Run `{UP}` to use one address again."),
        }),
        None => Err(NotOurs {
            what: format!("your archive's server is not running on port {port}"),
            hint: format!("Run `{UP}` to start it."),
        }),
    }
}

pub(crate) fn is_taken(port: u16) -> bool {
    is_address_taken((Ipv4Addr::LOCALHOST, port).into())
}

pub(crate) fn is_address_taken(address: SocketAddr) -> bool {
    TcpListener::bind(address).is_err_and(|e| e.kind() == io::ErrorKind::AddrInUse)
}
