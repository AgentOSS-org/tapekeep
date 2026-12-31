use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::Client;
use tapekeep_schema::collectors::{CollectorStatus, HeartbeatRequest};
use tapekeep_schema::{PROTOCOL_HEADER, PROTOCOL_VERSION};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::ClientConfig;
use crate::collect::server_id;
use crate::own_server::proven_url;

const EVERY: Duration = Duration::from_secs(60);
const AFTER_NO_CONNECTION: Duration = Duration::from_secs(10);
const ANSWER_LIMIT: Duration = Duration::from_secs(10);
const LAST_WORD_LIMIT: Duration = Duration::from_secs(1);

#[derive(Clone, PartialEq)]
struct Target {
    url: String,
    token: String,
    archive: Option<PathBuf>,
    client_id: String,
}

impl Target {
    fn of(cfg: &ClientConfig) -> Option<Self> {
        let server = server_id(cfg);
        Some(Self {
            url: cfg.server_url.clone()?,
            token: cfg.token.clone()?,
            archive: (!server.starts_with("http")).then(|| server.into()),
            client_id: cfg.client_id.clone(),
        })
    }

    // why: the server may be older or away, and neither may disturb the recording or fill its log
    async fn tell(&self, http: &Client, status: CollectorStatus) -> Heard {
        let Ok(url) = proven_url(http, &self.url, self.archive.as_deref()).await else {
            return Heard::Nothing;
        };
        let sent = http
            .post(format!("{url}/v1/collector/heartbeat"))
            .bearer_auth(&self.token)
            .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
            .timeout(ANSWER_LIMIT)
            .json(&HeartbeatRequest {
                client_id: Some(self.client_id.clone()),
                status: Some(status.as_str().into()),
                collector_version: Some(env!("CARGO_PKG_VERSION").into()),
            })
            .send()
            .await;
        match sent {
            Ok(answer) if answer.status().is_success() => Heard::Noted,
            Ok(_) => Heard::Refused,
            Err(_) => Heard::Nothing,
        }
    }
}

#[derive(PartialEq)]
enum Heard {
    Noted,
    Refused,
    Nothing,
}

// why: a task of its own goes on while a long log is read or a large batch is sent
pub(crate) struct Heartbeat {
    http: Client,
    target: watch::Sender<Option<Target>>,
    is_known: Arc<AtomicBool>,
    beating: JoinHandle<()>,
}

impl Heartbeat {
    pub fn start(http: &Client) -> Self {
        let target = watch::Sender::new(None);
        let is_known = Arc::new(AtomicBool::new(false));
        let beating = tokio::spawn(beat(
            http.clone(),
            target.subscribe(),
            Arc::clone(&is_known),
        ));
        Self {
            http: http.clone(),
            target,
            is_known,
            beating,
        }
    }

    // why: only the program that collects may report, or one that merely waits would hide that it stopped
    pub fn collects(&self, cfg: &ClientConfig) {
        let now = Target::of(cfg);
        self.target.send_if_modified(|before| {
            let is_new = *before != now;
            *before = now;
            is_new
        });
    }

    pub async fn stop(self) {
        self.beating.abort();
        let target = self.target.borrow().clone();
        if let Some(target) = target.filter(|_| self.is_known.load(Ordering::Relaxed)) {
            let last_word = target.tell(&self.http, CollectorStatus::Stopped);
            let _ = tokio::time::timeout(LAST_WORD_LIMIT, last_word).await;
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.beating.abort();
    }
}

async fn beat(http: Client, mut target: watch::Receiver<Option<Target>>, known: Arc<AtomicBool>) {
    loop {
        let now = target.borrow_and_update().clone();
        let pause = match now {
            Some(now) => match now.tell(&http, CollectorStatus::Active).await {
                Heard::Nothing => AFTER_NO_CONNECTION,
                heard => {
                    known.store(heard == Heard::Noted, Ordering::Relaxed);
                    EVERY
                }
            },
            None => EVERY,
        };
        tokio::select! {
            changed = target.changed() => if changed.is_err() {
                return;
            },
            () = tokio::time::sleep(pause) => {}
        }
    }
}
