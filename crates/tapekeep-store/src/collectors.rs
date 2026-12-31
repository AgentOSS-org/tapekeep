use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use tapekeep_schema::collectors::{
    CollectorStatus, CollectorsStatus, DEFAULT_CLIENT_ID, DeveloperStatus, MAX_CLIENT_ID_BYTES,
    MAX_COLLECTOR_VERSION_BYTES, RecordingState, STALE_AFTER_SECS, is_printable,
};

use crate::db::{Db, args, caller_args};
use crate::observability::{bad_input, team_of};
use crate::{CallerContext, StoreError};

const MAX_COLLECTORS_OF_A_PERSON: i64 = 50;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewHeartbeat {
    pub client_id: Option<String>,
    pub status: CollectorStatus,
    pub collector_version: Option<String>,
}

pub(crate) const NOTE_UPLOAD_SQL: &str = "INSERT INTO collector_heartbeats
    (team_id, actor_handle, client_id, status, last_seen_at, last_upload_at)
    VALUES ($1,$2,$3,'active',$4,$4)
    ON CONFLICT (team_id, actor_handle, client_id) DO UPDATE SET
      status = excluded.status,
      last_seen_at = excluded.last_seen_at,
      last_upload_at = excluded.last_upload_at";

pub(crate) fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

// why: an upload is stored whatever it calls its collector, so an odd name must not refuse it here
pub(crate) fn client_or_default(client_id: &str) -> &str {
    let id = client_id.trim();
    if is_printable(id, MAX_CLIENT_ID_BYTES) {
        id
    } else {
        DEFAULT_CLIENT_ID
    }
}

fn printable(what: &str, told: Option<String>, most: usize) -> Result<Option<String>, StoreError> {
    let told = told.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    match told {
        Some(t) if !is_printable(&t, most) => Err(bad_input(format!(
            "{what} may have at most {most} printable ASCII characters"
        ))),
        told => Ok(told),
    }
}

pub(crate) async fn note(
    db: &dyn Db,
    caller: &CallerContext,
    beat: NewHeartbeat,
) -> Result<(), StoreError> {
    let team = team_of(caller)?;
    let client = printable("client_id", beat.client_id, MAX_CLIENT_ID_BYTES)?;
    let version = printable(
        "collector_version",
        beat.collector_version,
        MAX_COLLECTOR_VERSION_BYTES,
    )?;
    db.run(
        "INSERT INTO collector_heartbeats
         (team_id, actor_handle, client_id, status, collector_version, last_seen_at)
         VALUES ($1,$2,$3,$4,$5,$6)
         ON CONFLICT (team_id, actor_handle, client_id) DO UPDATE SET
           status = excluded.status,
           collector_version = COALESCE(excluded.collector_version,
                                        collector_heartbeats.collector_version),
           last_seen_at = excluded.last_seen_at",
        &args![
            team,
            &caller.actor_handle,
            client.as_deref().unwrap_or(DEFAULT_CLIENT_ID),
            beat.status.as_str(),
            version,
            stamp(Utc::now()),
        ],
    )
    .await?;
    // why: a token can name any number of collectors, and only the newest say anything about now
    db.run(
        "DELETE FROM collector_heartbeats
         WHERE team_id = $1 AND actor_handle = $2 AND client_id NOT IN (
             SELECT client_id FROM collector_heartbeats
             WHERE team_id = $1 AND actor_handle = $2
             ORDER BY last_seen_at DESC, client_id LIMIT $3)",
        &args![team, &caller.actor_handle, MAX_COLLECTORS_OF_A_PERSON],
    )
    .await?;
    Ok(())
}

#[derive(Debug, Default)]
struct Person {
    beats: Vec<(CollectorStatus, DateTime<Utc>)>,
    last_upload: Option<DateTime<Utc>>,
}

fn parsed(at: Option<String>) -> Option<DateTime<Utc>> {
    let at = DateTime::parse_from_rfc3339(&at?).ok()?;
    Some(at.with_timezone(&Utc))
}

fn shown(at: Option<DateTime<Utc>>) -> Option<String> {
    at.map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true))
}

impl Person {
    fn uploaded(&mut self, at: Option<DateTime<Utc>>) {
        self.last_upload = self.last_upload.max(at);
    }

    fn status(&self, handle: &str, is_self: bool, now: DateTime<Utc>) -> DeveloperStatus {
        let is_fresh = |at: DateTime<Utc>| (now - at).num_seconds() <= STALE_AFTER_SECS;
        let latest = self.beats.iter().max_by_key(|(_, at)| *at);
        let active = self
            .beats
            .iter()
            .filter(|(status, at)| *status == CollectorStatus::Active && is_fresh(*at))
            .count();
        // why: a collector from before heartbeats shows only by what it uploads
        let active = match (latest, self.last_upload) {
            (None, Some(at)) if is_fresh(at) => 1,
            _ => i64::try_from(active).unwrap_or(i64::MAX),
        };
        let state = match (latest, self.last_upload) {
            _ if active > 0 => RecordingState::Recording,
            (Some((CollectorStatus::Stopped, _)), _) => RecordingState::Stopped,
            (None, None) => RecordingState::Never,
            _ => RecordingState::Offline,
        };
        DeveloperStatus {
            actor_handle: handle.to_string(),
            state,
            last_seen_at: shown(latest.map(|(_, at)| *at).or(self.last_upload)),
            last_upload_at: shown(self.last_upload),
            active_collectors: active,
            is_self,
        }
    }
}

pub(crate) async fn status(
    db: &dyn Db,
    caller: &CallerContext,
) -> Result<CollectorsStatus, StoreError> {
    let who = db.who();
    let mut people: BTreeMap<String, Person> = BTreeMap::new();
    people.entry(caller.actor_handle.clone()).or_default();
    // why: only sessions the reader may open count, or this would tell when somebody worked on a hidden one
    let uploads = db
        .rows(
            &format!(
                "SELECT s.actor_handle, MAX(s.last_ingested_at {}) FROM sessions s
                 WHERE {} GROUP BY s.actor_handle",
                who.by_bytes,
                who.session("s")
            ),
            &caller_args(caller),
        )
        .await?;
    for row in uploads {
        let person = people.entry(row.text(0)).or_default();
        person.uploaded(parsed(row.opt_text(1)));
    }
    let teams = args![caller.team_ids.clone()];
    // why: a token limited to some repositories may only learn of the people who worked in them
    if caller.allowed_repos.is_none() {
        let members = db
            .rows(
                &format!(
                    "SELECT o.handle FROM operators o
                     JOIN operator_teams ot ON ot.operator_id = o.operator_id
                     WHERE ot.team_id {} AND o.disabled_at IS NULL",
                    who.in_teams
                ),
                &teams,
            )
            .await?;
        for row in members {
            people.entry(row.text(0)).or_default();
        }
    }
    let beats = db
        .rows(
            &format!(
                "SELECT actor_handle, status, last_seen_at, last_upload_at
                 FROM collector_heartbeats WHERE team_id {}",
                who.in_teams
            ),
            &teams,
        )
        .await?;
    for row in beats {
        let handle = row.text(0);
        if caller.allowed_repos.is_some() && !people.contains_key(&handle) {
            continue;
        }
        let person = people.entry(handle).or_default();
        let status = CollectorStatus::parse_str(&row.text(1)).unwrap_or_default();
        if let Some(at) = parsed(row.opt_text(2)) {
            person.beats.push((status, at));
        }
        person.uploaded(parsed(row.opt_text(3)));
    }
    let now = Utc::now();
    let mut developers: Vec<DeveloperStatus> = people
        .iter()
        .map(|(handle, person)| person.status(handle, *handle == caller.actor_handle, now))
        .collect();
    developers.sort_by_key(|d| !d.is_self);
    Ok(CollectorsStatus {
        server_time: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        stale_after_secs: STALE_AFTER_SECS,
        self_handle: caller.actor_handle.clone(),
        developers,
    })
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    #[test]
    fn the_state_of_a_person_follows_all_of_their_collectors() {
        use CollectorStatus::{Active, Stopped};
        let now = Utc::now();
        let cases = [
            (vec![], None, RecordingState::Never, 0),
            (vec![], Some(180), RecordingState::Recording, 1),
            (vec![], Some(182), RecordingState::Offline, 0),
            (vec![(Active, 180)], None, RecordingState::Recording, 1),
            (vec![(Active, 182)], None, RecordingState::Offline, 0),
            (vec![(Active, 182)], Some(5), RecordingState::Offline, 0),
            (vec![(Stopped, 1)], Some(5), RecordingState::Stopped, 0),
            (vec![(Stopped, 90_000)], None, RecordingState::Stopped, 0),
            (
                vec![(Stopped, 1), (Active, 30)],
                None,
                RecordingState::Recording,
                1,
            ),
            (
                vec![(Stopped, 900), (Active, 600)],
                None,
                RecordingState::Offline,
                0,
            ),
            (
                vec![(Active, 10), (Active, 20)],
                None,
                RecordingState::Recording,
                2,
            ),
        ];
        for (beats, upload, state, active) in cases {
            let ago = |secs: i64| now - Duration::seconds(secs);
            let person = Person {
                beats: beats.iter().map(|(s, secs)| (*s, ago(*secs))).collect(),
                last_upload: upload.map(ago),
            };
            let found = person.status("ann", true, now);
            assert_eq!(
                (found.state, found.active_collectors),
                (state, active),
                "{beats:?} {upload:?}"
            );
        }
    }
}
