use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;

use crate::otlp::{MAX_REMEMBERED, short_hash};

pub type Recall = Box<dyn FnMut(&str, &str) -> Option<Vec<String>> + Send>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remembered {
    pub session_id: String,
    pub key: String,
    pub place: usize,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable {
    pub session_id: String,
    pub key: String,
    pub place: usize,
}

#[derive(Default)]
pub(crate) struct Places {
    known: HashMap<(String, String), Vec<Place>>,
    changed: BTreeSet<(String, String, usize)>,
    recall: Option<Recall>,
    pub cannot_recall: bool,
    pub unreadable: Vec<Unreadable>,
    told_unreadable: HashSet<String>,
    // why: two calls in one request must not take the same place before their results are stored
    promised: HashMap<(String, String), Teller>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Place {
    told_by: Vec<(Teller, usize)>,
    // why: a place first met in the history of a call was said before that call started
    said_before: u64,
    // why: 1.0.0-rc.1 saved one text as `content`
    #[serde(alias = "content", deserialize_with = "one_or_more")]
    contents: Vec<String>,
    // why: two agents can run one command at one moment, and the message before it tells them apart
    #[serde(default)]
    after: Vec<String>,
    // why: 1.0.0-rc.1 named a result without the place of its call, and the archive has it under that name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    older_name: Option<String>,
    #[serde(skip)]
    is_older: bool,
}

fn read_place(row: &str) -> Option<Place> {
    let place: Place = serde_json::from_str(row).ok()?;
    Some(Place {
        is_older: row.contains(r#""content":"#),
        ..place
    })
}

fn one_or_more<'de, D: Deserializer<'de>>(row: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Contents {
        One(String),
        More(Vec<String>),
    }
    Ok(match Contents::deserialize(row)? {
        // why: 1.0.0-rc.1 also left it empty for a call without arguments
        Contents::One(content) if content.is_empty() => vec![content, short_hash(&json!({}))],
        Contents::One(content) => vec![content],
        Contents::More(contents) => contents,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Kind {
    Agent,
    Model,
    Tool,
    Event,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Teller {
    pub trace: String,
    pub span: String,
    pub parent: String,
    pub kind: Kind,
    pub start: u64,
    pub end: u64,
}

pub(crate) struct Said<'a> {
    pub session: &'a str,
    pub key: &'a str,
    // why: local models give the calls of every turn the same ids; empty means it was not sent
    pub content: Option<&'a str>,
    pub nth: usize,
    pub after: Option<&'a str>,
}

pub(crate) struct Answer {
    pub after: Option<String>,
    pub content: Option<String>,
    pub is_new: bool,
}

impl std::fmt::Debug for Places {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Places").finish_non_exhaustive()
    }
}

impl Places {
    pub fn start(&mut self, recall: Recall) {
        *self = Self {
            recall: Some(recall),
            told_unreadable: std::mem::take(&mut self.told_unreadable),
            ..Self::default()
        };
    }

    pub fn take_changes(&mut self) -> Vec<Remembered> {
        let changed = std::mem::take(&mut self.changed);
        let row = |(session_id, key, place): (String, String, usize)| {
            let places = self.known.get(&(session_id.clone(), key.clone()))?;
            Some(Remembered {
                value: serde_json::to_string(places.get(place - 1)?).ok()?,
                session_id,
                key,
                place,
            })
        };
        changed.into_iter().filter_map(row).collect()
    }

    pub fn repeated(&mut self, said: &Said<'_>, by: &Teller) -> usize {
        loop {
            let places = self.of(said).iter().enumerate();
            let mut same = places.filter(|(_, p)| p.has_exactly(said));
            if let Some((place, _)) = same.nth(said.nth - 1) {
                return place + 1;
            }
            self.add(said, None, by.start);
        }
    }

    // why: ids of calls repeat, also between agents of one session, so the result shows which call it is
    pub fn line_up(&mut self, said: &Said<'_>, answers: &[Answer], by: &Teller) -> Vec<usize> {
        let places = self.of(said).iter().enumerate();
        let same = places.filter(|(_, p)| p.has_exactly(said));
        let same = same.map(|(n, p)| {
            (
                n + 1,
                p.is_before(by),
                p.is_in_trace_of(by),
                p.after.clone(),
            )
        });
        let same: Vec<_> = same.collect();
        let mut earlier = Vec::new();
        for (place, _, in_trace, after) in same.iter().filter(|(_, is_before, ..)| *is_before) {
            let id = said.key.strip_prefix("call:").unwrap_or_default();
            let key = format!("result:{id}@{place}");
            let results = self.of(&Said { key: &key, ..*said });
            let results = results.clone();
            let promised = self.promised.get(&(said.session.to_string(), key));
            earlier.push((*place, *in_trace, after, results, promised.cloned()));
        }
        let is_short = earlier.len() < answers.len();
        let mut found = vec![None; answers.len()];
        for (n, answer) in answers.iter().enumerate().rev() {
            let free = earlier
                .iter()
                .filter(|(place, ..)| !found.contains(&Some(*place)));
            let ranked = free.filter_map(|(place, in_trace, after, results, promised)| {
                let told_by = || results.iter().flat_map(|r| &r.told_by).map(|(t, _)| t);
                let tellers = || told_by().chain(promised);
                let mut contents = results.iter().flat_map(|r| &r.contents);
                let is_empty = results.iter().all(|r| r.contents.is_empty());
                let is_equal = answer
                    .content
                    .as_ref()
                    .is_some_and(|a| contents.any(|c| c == a));
                let is_own = tellers().any(|t| t.is_same_call_as(by));
                let is_taken = tellers().any(|t| t.kind == by.kind && !t.is_same_call_as(by));
                let follows = answer.after.as_ref().is_some_and(|a| after.contains(a));
                // why: a slow reply comes in a request of its own, without the message before it
                let may_follow = follows || after.is_empty() || answer.after.is_none();
                let rank = match answer.is_new {
                    true => [is_own, !is_taken, follows, may_follow, *in_trace, is_equal],
                    false => [is_equal, follows, may_follow, *in_trace, false, false],
                };
                (is_equal || is_empty || !is_short).then_some((rank, *place))
            });
            found[n] = ranked.max().map(|(_, place)| place);
            if let (true, Some(place)) = (answer.is_new, found[n]) {
                if self.promised.len() > MAX_REMEMBERED {
                    self.promised.clear();
                }
                let id = said.key.strip_prefix("call:").unwrap_or_default();
                let key = (said.session.to_string(), format!("result:{id}@{place}"));
                self.promised.entry(key).or_insert_with(|| by.clone());
            }
        }
        let later = same.iter().filter(|(_, is_before, ..)| !is_before);
        let mut later = later.map(|(place, ..)| *place);
        let found = found.into_iter();
        let mut places = Vec::new();
        for (place, answer) in found.zip(answers) {
            let after = answer.after.as_deref();
            let said = Said { after, ..*said };
            let place = place.or_else(|| later.next());
            places.push(place.unwrap_or_else(|| self.add(&said, None, by.start)));
        }
        places
    }

    pub fn has(&mut self, session: &str, key: &str, content: Option<&str>) -> bool {
        let said = Said {
            session,
            key,
            content,
            nth: 1,
            after: None,
        };
        self.of(&said).iter().any(|p| p.has_exactly(&said))
    }

    // why: 0 stands for a message that was only ever seen in a history
    pub fn find(
        &mut self,
        session: &str,
        key: &str,
        content: Option<&str>,
        nth: usize,
    ) -> Option<u64> {
        let said = Said {
            session,
            key,
            content,
            nth,
            after: None,
        };
        let mut same = self.of(&said).iter().filter(|p| p.has_exactly(&said));
        let place = same.nth(nth - 1)?;
        let first = place.told_by.iter().map(|(t, _)| t.start).min();
        Some(first.unwrap_or(0))
    }

    // why: a message can wait while a later call with the same id is told, and it answers an earlier one
    pub fn last_told(&mut self, session: &str, call_id: &str, before: u64) -> Option<u64> {
        let said = Said {
            session,
            key: &format!("call:{call_id}"),
            content: None,
            nth: 1,
            after: None,
        };
        let first_told = |p: &Place| p.told_by.iter().map(|(t, _)| t.start).min().unwrap_or(0);
        let mut calls = self.of(&said).iter().map(first_told);
        calls.rfind(|start| *start < before)
    }

    // why: a result can come without its call, and the ids of calls repeat
    pub fn call_before(&mut self, session: &str, id: &str, by: &Teller) -> Option<usize> {
        let said = |key| Said {
            session,
            key,
            content: None,
            nth: 1,
            after: None,
        };
        let key = format!("call:{id}");
        let places = self.of(&said(&key));
        let is_earlier = |p: &Place| p.is_before(by) || p.is_told_earlier_in_span(by);
        places.iter().rposition(is_earlier).map(|place| place + 1)
    }

    pub fn is_told_by_another(&mut self, session: &str, key: &str, by: &Teller) -> bool {
        let said = Said {
            session,
            key,
            content: None,
            nth: 1,
            after: None,
        };
        let mut tellers = self.of(&said).iter().flat_map(|p| &p.told_by);
        tellers.any(|(t, _)| t.kind == by.kind && t != by)
    }

    pub fn end_of_history(
        &mut self,
        session: &str,
        call: &(String, String),
    ) -> Option<(u64, String)> {
        let key = format!("history:{} {}", call.0, call.1);
        let said = Said {
            session,
            key: &key,
            content: None,
            nth: 1,
            after: None,
        };
        let place = self.of(&said).first()?;
        Some((place.said_before, place.contents.first()?.clone()))
    }

    pub fn set_end_of_history(&mut self, session: &str, call: &(String, String), end: (u64, &str)) {
        let key = format!("history:{} {}", call.0, call.1);
        let said = Said {
            session,
            key: &key,
            content: Some(end.1),
            nth: 1,
            after: None,
        };
        self.of(&said).clear();
        self.add(&said, None, end.0);
    }

    pub fn told(&mut self, said: &Said<'_>, by: &Teller) -> usize {
        let places = self.of(said);
        let told_before = |p: &Place| p.told_by.iter().any(|(t, n)| t == by && *n == said.nth);
        if let Some(own) = places.iter().position(told_before) {
            return own + 1;
        }
        let Some(same) = places.iter().position(|p| p.can_be_told_by(by, said)) else {
            return self.add(said, Some(by), 0);
        };
        if let Some(place) = places.get_mut(same) {
            place.tell(said, by);
        }
        self.has_changed(said, same + 1)
    }

    // why: a call has one result, but the tool's span may write it in another form than the next call
    pub fn answered(&mut self, said: &Said<'_>, by: &Teller) -> usize {
        let key = (said.session.to_string(), said.key.to_string());
        self.promised.remove(&key);
        let places = self.of(said);
        let is_told = |p: &Place| {
            !p.told_by.is_empty()
                && (p.told_by.iter().any(|(t, _)| t.kind == by.kind) || !p.is_in_trace_of(by))
        };
        let known = places.iter().position(|p| p.has_exactly(said));
        let Some(place) = known.or_else(|| places.iter().position(|p| !is_told(p))) else {
            return self.add(said, Some(by), 0);
        };
        let Some(found) = places.get_mut(place).filter(|p| !is_told(p)) else {
            return place + 1;
        };
        found.tell(said, by);
        self.has_changed(said, place + 1)
    }

    fn add(&mut self, said: &Said<'_>, by: Option<&Teller>, said_before: u64) -> usize {
        let places = self.of(said);
        places.push(Place {
            told_by: by.map(|t| (t.clone(), said.nth)).into_iter().collect(),
            said_before,
            contents: said.content.map(str::to_string).into_iter().collect(),
            after: said.after.map(str::to_string).into_iter().collect(),
            older_name: None,
            is_older: false,
        });
        let place = places.len();
        self.has_changed(said, place)
    }

    fn has_changed(&mut self, said: &Said<'_>, place: usize) -> usize {
        self.changed
            .insert((said.session.into(), said.key.into(), place));
        place
    }

    pub fn name(&mut self, said: &Said<'_>, place: usize) -> String {
        let known = self.of(said).get(place - 1);
        let older = known.and_then(|p| p.older_name.clone());
        older.unwrap_or_else(|| format!("{}:{place}", said.key))
    }

    fn of(&mut self, said: &Said<'_>) -> &mut Vec<Place> {
        let (recall, cannot) = (&mut self.recall, &mut self.cannot_recall);
        let changed = &mut self.changed;
        let (unreadable, told) = (&mut self.unreadable, &mut self.told_unreadable);
        let key = (said.session.to_string(), said.key.to_string());
        self.known.entry(key).or_insert_with_key(|(session, key)| {
            let Some(recall) = recall else {
                return Vec::new();
            };
            let mut read = |key: &str| {
                let rows = recall(session, key);
                *cannot |= rows.is_none();
                let places: Vec<_> = rows.iter().flatten().map(|r| read_place(r)).collect();
                if let Some(first) = places.iter().position(Option::is_none)
                    && told.insert(session.clone())
                {
                    unreadable.push(Unreadable {
                        session_id: session.clone(),
                        key: key.to_string(),
                        place: first + 1,
                    });
                }
                places
            };
            // why: a row that cannot be read keeps its place, or the next message would get an id the archive has
            let places = read(key).into_iter().map(Option::unwrap_or_default);
            let mut places: Vec<_> = places.collect();
            if places.is_empty()
                && let Some((id, call)) =
                    key.strip_prefix("result:").and_then(|k| k.rsplit_once('@'))
                && let Ok(call) = call.parse::<usize>()
                && let Some(Some(mut place)) =
                    read(&format!("result:{id}")).into_iter().nth(call - 1)
                // why: this version also stores an output there if nobody told its call
                && place.is_older
            {
                place.older_name = Some(format!("result:{id}:{call}"));
                places.push(place);
                changed.insert((session.clone(), key.clone(), 1));
            }
            places
        })
    }
}

impl Place {
    fn is_in_trace_of(&self, by: &Teller) -> bool {
        self.told_by.iter().any(|(t, _)| t.is_in_trace_of(by))
    }

    fn tell(&mut self, said: &Said<'_>, by: &Teller) {
        self.told_by.push((by.clone(), said.nth));
        if !self.has_exactly(said) {
            self.contents.extend(said.content.map(str::to_string));
        }
        if let Some(after) = said.after.filter(|a| !self.after.iter().any(|b| a == b)) {
            self.after.push(after.to_string());
        }
    }

    fn is_before(&self, by: &Teller) -> bool {
        match self.told_by.is_empty() {
            true => self.said_before <= by.start,
            false => {
                let tellers = || self.told_by.iter().map(|(t, _)| t);
                tellers().any(|t| t.start < by.start) && !tellers().any(|t| t.is_in_span_of(by))
            }
        }
    }

    fn is_told_earlier_in_span(&self, by: &Teller) -> bool {
        let is_event = |t: &Teller| t.kind == Kind::Event && by.kind == Kind::Event;
        let mut tellers = self.told_by.iter().map(|(t, _)| t);
        tellers.any(|t| is_event(t) && t.is_in_span_of(by) && t.start < by.start)
    }

    fn has_exactly(&self, said: &Said<'_>) -> bool {
        let has = |c: &str| self.contents.iter().any(|known| known == c);
        said.content.is_none_or(has)
    }

    fn can_be_told_by(&self, by: &Teller, said: &Said<'_>) -> bool {
        let is_unknown = |c: &str| c.is_empty();
        let is_equal = self.has_exactly(said)
            || said.content.is_some_and(is_unknown)
            || self.contents.iter().all(|c| is_unknown(c));
        if self.told_by.is_empty() {
            return is_equal && by.start < self.said_before;
        }
        let tellers = || self.told_by.iter().map(|(t, _)| t);
        if tellers().any(|t| t.kind == by.kind && !t.is_about_the_same_as(by)) {
            return false;
        }
        is_equal && (said.content.is_some() || tellers().any(|t| t.is_about_the_same_as(by)))
    }
}

impl Teller {
    pub fn call(&self, session: &str, id: &str) -> String {
        format!("{session} {} {} {id}", self.trace, self.span)
    }

    fn is_in_trace_of(&self, other: &Self) -> bool {
        !self.trace.is_empty() && self.trace == other.trace
    }

    fn is_in_span_of(&self, other: &Self) -> bool {
        self.is_in_trace_of(other) && self.span == other.span
    }

    fn is_same_call_as(&self, other: &Self) -> bool {
        self == other || (self.kind == other.kind && self.is_in_span_of(other))
    }

    fn is_about_the_same_as(&self, other: &Self) -> bool {
        if !self.is_in_trace_of(other) {
            return false;
        }
        if self.span == other.span {
            return self.kind != other.kind;
        }
        self.parent == other.span
            || other.parent == self.span
            || (self.kind != other.kind
                && (self.is_agent_around(other) || other.is_agent_around(self)))
    }

    fn is_agent_around(&self, other: &Self) -> bool {
        self.kind == Kind::Agent && self.start <= other.start && other.end <= self.end
    }
}
