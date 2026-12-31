use std::sync::{Arc, Mutex};

use serde::Serialize;
use tapekeep_schema::Visibility;
use tapekeep_schema::observability::{ScoreCreated, SignalHitNotice, TraceIngested};
use tokio::sync::broadcast;

use crate::CallerContext;

const WAITING_EVENTS: usize = 1024;
pub const MAX_LIVE_STREAMS: usize = 256;

pub type LiveEvents = broadcast::Receiver<Arc<LiveEvent>>;

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum LiveBody {
    TraceIngested(TraceIngested),
    SignalHit(SignalHitNotice),
    ScoreCreated(ScoreCreated),
}

#[derive(Debug, Clone)]
pub(crate) struct SessionOwner {
    pub team_id: String,
    pub actor_handle: String,
    pub visibility: Visibility,
    pub repo_slug: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LiveEvent {
    pub(crate) owner: SessionOwner,
    pub body: LiveBody,
}

impl LiveEvent {
    pub fn name(&self) -> &'static str {
        match self.body {
            LiveBody::TraceIngested(_) => "trace_ingested",
            LiveBody::SignalHit(_) => "signal_hit",
            LiveBody::ScoreCreated(_) => "score_created",
        }
    }

    // why: the same rule as for reading the session, so the stream names nothing that its reader may not open
    pub fn is_visible_to(&self, caller: &CallerContext) -> bool {
        let owner = &self.owner;
        caller.team_ids.contains(&owner.team_id)
            && (owner.visibility == Visibility::Team
                || owner.actor_handle == caller.actor_handle
                || caller.role.can_audit_private())
            && caller.allowed_repos.as_ref().is_none_or(|allowed| {
                owner
                    .repo_slug
                    .as_ref()
                    .is_some_and(|repo| allowed.contains(repo))
            })
    }
}

#[derive(Clone)]
pub struct LiveFeed(Arc<Mutex<Option<broadcast::Sender<Arc<LiveEvent>>>>>);

impl Default for LiveFeed {
    fn default() -> Self {
        let (sender, _) = broadcast::channel(WAITING_EVENTS);
        Self(Arc::new(Mutex::new(Some(sender))))
    }
}

impl LiveFeed {
    fn with<T>(&self, f: impl FnOnce(&broadcast::Sender<Arc<LiveEvent>>) -> T) -> Option<T> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(f)
    }

    pub(crate) fn is_watched(&self) -> bool {
        self.with(|sender| sender.receiver_count() > 0)
            .unwrap_or(false)
    }

    pub(crate) fn publish(&self, events: Vec<LiveEvent>) {
        self.with(|sender| {
            for event in events {
                let _ = sender.send(Arc::new(event));
            }
        });
    }

    pub(crate) fn subscribe(&self) -> Option<LiveEvents> {
        self.with(|sender| (sender.receiver_count() < MAX_LIVE_STREAMS).then(|| sender.subscribe()))
            .flatten()
    }

    // why: a server that stops waits for its open answers, and a live stream would never end by itself
    pub(crate) fn end(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}
