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
    known: HashMap<(String, String), SlotList>,
    changed: BTreeSet<(String, String, usize)>,
    recall: Option<Recall>,
    pub cannot_recall: bool,
    pub unreadable: Vec<Unreadable>,
    told_unreadable: HashSet<String>,
    // why: two calls in one request must not take the same place before their results are stored
    promised: HashMap<(String, String), Teller>,
}

// why: tracks the maximum `said_before` across untold slots for O(log N) lookup of the first slot > start
#[derive(Default)]
struct MaxTree {
    cap: usize,
    nodes: Vec<u64>,
}

impl MaxTree {
    fn set(&mut self, idx: usize, val: u64) {
        if idx >= self.cap {
            let new_cap = (idx + 1).next_power_of_two().max(4);
            let mut nodes = vec![0; new_cap * 2];
            if self.cap > 0 {
                nodes[new_cap..new_cap + self.cap]
                    .copy_from_slice(&self.nodes[self.cap..self.cap * 2]);
                for i in (1..new_cap).rev() {
                    nodes[i] = nodes[i << 1].max(nodes[(i << 1) | 1]);
                }
            }
            self.cap = new_cap;
            self.nodes = nodes;
        }
        let mut pos = self.cap + idx;
        self.nodes[pos] = val;
        while pos > 1 {
            pos >>= 1;
            self.nodes[pos] = self.nodes[pos << 1].max(self.nodes[(pos << 1) | 1]);
        }
    }

    fn first_gt_from(&self, start: usize, threshold: u64) -> Option<usize> {
        if self.cap == 0 || start >= self.cap || self.nodes[1] <= threshold {
            return None;
        }
        self.find(1, 0, self.cap - 1, start, threshold)
    }

    fn find(
        &self,
        node: usize,
        left: usize,
        right: usize,
        start: usize,
        threshold: u64,
    ) -> Option<usize> {
        if right < start || self.nodes[node] <= threshold {
            return None;
        }
        if left == right {
            return Some(left);
        }
        let mid = left + (right - left) / 2;
        self.find(node << 1, left, mid, start, threshold)
            .or_else(|| self.find((node << 1) | 1, mid + 1, right, start, threshold))
    }
}

#[derive(Default)]
struct SlotList {
    places: Vec<Place>,
    by_content: HashMap<String, Vec<usize>>,
    by_teller: HashMap<(Teller, usize), usize>,
    by_trace: HashMap<String, BTreeSet<usize>>,
    untold: BTreeSet<usize>,
    untold_tree: MaxTree,
    untold_unknown: BTreeSet<usize>,
    untold_by_content: HashMap<String, BTreeSet<usize>>,
    told_without_kind: [BTreeSet<usize>; 4],
    told_without_kind_unknown: [BTreeSet<usize>; 4],
    told_without_kind_content: [HashMap<String, BTreeSet<usize>>; 4],
}

impl SlotList {
    fn insert_sorted(indices: &mut Vec<usize>, idx: usize) {
        if indices.last().is_none_or(|&last| idx > last) {
            indices.push(idx);
        } else if let Err(pos) = indices.binary_search(&idx) {
            indices.insert(pos, idx);
        }
    }

    fn remove_from_map_set(map: &mut HashMap<String, BTreeSet<usize>>, key: &str, idx: usize) {
        if let Some(set) = map.get_mut(key) {
            set.remove(&idx);
            if set.is_empty() {
                map.remove(key);
            }
        }
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    fn push(&mut self, place: Place) -> usize {
        let idx = self.places.len();
        let is_unknown = place.contents.iter().all(String::is_empty);
        for c in &place.contents {
            Self::insert_sorted(self.by_content.entry(c.clone()).or_default(), idx);
        }
        if place.told_by.is_empty() {
            self.untold.insert(idx);
            self.untold_tree.set(idx, place.said_before);
            if is_unknown {
                self.untold_unknown.insert(idx);
            }
            for c in place.contents.iter().filter(|c| !c.is_empty()) {
                self.untold_by_content
                    .entry(c.clone())
                    .or_default()
                    .insert(idx);
            }
        } else {
            let mut has_kind = [false; 4];
            for (t, n) in &place.told_by {
                has_kind[t.kind.index()] = true;
                self.by_teller
                    .entry((t.clone(), *n))
                    .and_modify(|min| *min = (*min).min(idx))
                    .or_insert(idx);
                if !t.trace.is_empty() {
                    self.by_trace
                        .entry(t.trace.clone())
                        .or_default()
                        .insert(idx);
                }
            }
            for (k, &present) in has_kind.iter().enumerate() {
                if !present {
                    self.told_without_kind[k].insert(idx);
                    if is_unknown {
                        self.told_without_kind_unknown[k].insert(idx);
                    }
                    for c in place.contents.iter().filter(|c| !c.is_empty()) {
                        self.told_without_kind_content[k]
                            .entry(c.clone())
                            .or_default()
                            .insert(idx);
                    }
                }
            }
        }
        self.places.push(place);
        idx
    }

    fn tell(&mut self, idx: usize, said: &Said<'_>, by: &Teller) {
        let place = &mut self.places[idx];
        let was_untold = place.told_by.is_empty();
        let was_unknown = place.contents.iter().all(String::is_empty);
        let mut had_kind = [false; 4];
        for (t, _) in &place.told_by {
            had_kind[t.kind.index()] = true;
        }
        let added_content = said
            .content
            .filter(|_| !place.has_exactly(said))
            .map(str::to_string);
        place.tell(said, by);
        let now_unknown = place.contents.iter().all(String::is_empty);
        let now_kind = by.kind.index();

        if let Some(ref c) = added_content {
            Self::insert_sorted(self.by_content.entry(c.clone()).or_default(), idx);
        }
        self.by_teller
            .entry((by.clone(), said.nth))
            .and_modify(|min| *min = (*min).min(idx))
            .or_insert(idx);
        if !by.trace.is_empty() {
            self.by_trace
                .entry(by.trace.clone())
                .or_default()
                .insert(idx);
        }

        if was_untold {
            self.untold.remove(&idx);
            self.untold_tree.set(idx, 0);
            if was_unknown {
                self.untold_unknown.remove(&idx);
            }
            for c in self.places[idx].contents.iter().filter(|c| !c.is_empty()) {
                Self::remove_from_map_set(&mut self.untold_by_content, c, idx);
            }
            for k in 0..4 {
                if k != now_kind {
                    self.told_without_kind[k].insert(idx);
                    if now_unknown {
                        self.told_without_kind_unknown[k].insert(idx);
                    }
                    for c in self.places[idx].contents.iter().filter(|c| !c.is_empty()) {
                        self.told_without_kind_content[k]
                            .entry(c.clone())
                            .or_default()
                            .insert(idx);
                    }
                }
            }
        } else {
            if !had_kind[now_kind] {
                self.told_without_kind[now_kind].remove(&idx);
                if was_unknown {
                    self.told_without_kind_unknown[now_kind].remove(&idx);
                }
                for c in self.places[idx].contents.iter().filter(|c| !c.is_empty()) {
                    Self::remove_from_map_set(
                        &mut self.told_without_kind_content[now_kind],
                        c,
                        idx,
                    );
                }
            }
            for (k, &present) in had_kind.iter().enumerate() {
                if k != now_kind && !present {
                    if was_unknown && !now_unknown {
                        self.told_without_kind_unknown[k].remove(&idx);
                    }
                    if let Some(ref c) = added_content
                        && !c.is_empty()
                    {
                        self.told_without_kind_content[k]
                            .entry(c.clone())
                            .or_default()
                            .insert(idx);
                    }
                }
            }
        }
    }

    fn count_exact(&self, content: Option<&str>) -> usize {
        match content {
            None => self.places.len(),
            Some(c) => self.by_content.get(c).map_or(0, Vec::len),
        }
    }

    fn first_exact(&self, content: Option<&str>) -> Option<usize> {
        match content {
            None => (!self.places.is_empty()).then_some(0),
            Some(c) => self.by_content.get(c)?.first().copied(),
        }
    }

    fn nth_exact(&self, content: Option<&str>, nth: usize) -> Option<usize> {
        match content {
            None => (nth >= 1 && nth <= self.places.len()).then(|| nth - 1),
            Some(c) => self.by_content.get(c)?.get(nth - 1).copied(),
        }
    }

    fn exact_indices(&self, content: Option<&str>) -> Vec<usize> {
        match content {
            None => (0..self.places.len()).collect(),
            Some(c) => self.by_content.get(c).cloned().unwrap_or_default(),
        }
    }

    fn first_untold_in_set(
        &self,
        set: &BTreeSet<usize>,
        start: u64,
        limit: Option<usize>,
    ) -> Option<usize> {
        let mut cursor = self.untold_tree.first_gt_from(0, start)?;
        loop {
            if limit.is_some_and(|best| cursor >= best) {
                return None;
            }
            let &idx = set.range(cursor..).next()?;
            if limit.is_some_and(|best| idx >= best) {
                return None;
            }
            if self.places[idx].said_before > start {
                return Some(idx);
            }
            cursor = self.untold_tree.first_gt_from(idx + 1, start)?;
        }
    }

    fn find_can_be_told(&self, by: &Teller, said: &Said<'_>) -> Option<usize> {
        let mut best: Option<usize> = None;
        let consider = |best: &mut Option<usize>, idx: usize| {
            if best.is_none_or(|b| idx < b) && self.places[idx].can_be_told_by(by, said) {
                *best = Some(idx);
            }
        };
        match said.content {
            None | Some("") => {
                if let Some(idx) = self.untold_tree.first_gt_from(0, by.start) {
                    consider(&mut best, idx);
                }
            }
            Some(c) => {
                if let Some(set) = self.untold_by_content.get(c)
                    && let Some(idx) = self.first_untold_in_set(set, by.start, best)
                {
                    consider(&mut best, idx);
                }
                if let Some(idx) = self.first_untold_in_set(&self.untold_unknown, by.start, best) {
                    consider(&mut best, idx);
                }
            }
        }
        let kind = by.kind.index();
        match said.content {
            None => {}
            Some("") => {
                if let Some(&idx) = self.told_without_kind[kind].first() {
                    consider(&mut best, idx);
                }
            }
            Some(c) => {
                if let Some(set) = self.told_without_kind_content[kind].get(c)
                    && let Some(&idx) = set.first()
                {
                    consider(&mut best, idx);
                }
                if let Some(&idx) = self.told_without_kind_unknown[kind].first() {
                    consider(&mut best, idx);
                }
            }
        }
        if !by.trace.is_empty()
            && let Some(set) = self.by_trace.get(&by.trace)
        {
            for &idx in set {
                if best.is_some_and(|b| idx >= b) {
                    break;
                }
                if self.places[idx].can_be_told_by(by, said) {
                    best = Some(idx);
                    break;
                }
            }
        }
        best
    }

    fn find_unanswered(&self, by: &Teller) -> Option<usize> {
        let is_told = |p: &Place| {
            !p.told_by.is_empty()
                && (p.told_by.iter().any(|(t, _)| t.kind == by.kind) || !p.is_in_trace_of(by))
        };
        let mut best = self.untold.first().copied();
        if !by.trace.is_empty()
            && let Some(set) = self.by_trace.get(&by.trace)
        {
            for &idx in set {
                if best.is_some_and(|b| idx >= b) {
                    break;
                }
                if !is_told(&self.places[idx]) {
                    best = Some(idx);
                    break;
                }
            }
        }
        best
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Kind {
    Agent,
    Model,
    Tool,
    Event,
}

impl Kind {
    fn index(self) -> usize {
        match self {
            Self::Agent => 0,
            Self::Model => 1,
            Self::Tool => 2,
            Self::Event => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
            let slot = self.known.get(&(session_id.clone(), key.clone()))?;
            Some(Remembered {
                value: serde_json::to_string(slot.places.get(place - 1)?).ok()?,
                session_id,
                key,
                place,
            })
        };
        changed.into_iter().filter_map(row).collect()
    }

    pub fn repeated(&mut self, said: &Said<'_>, by: &Teller) -> usize {
        let slot = self.of(said);
        if let Some(place) = slot.nth_exact(said.content, said.nth) {
            return place + 1;
        }
        let missing = said.nth - slot.count_exact(said.content);
        let mut last = 0;
        for _ in 0..missing {
            last = self.add(said, None, by.start);
        }
        last
    }

    // why: ids of calls repeat, also between agents of one session, so the result shows which call it is
    pub fn line_up(&mut self, said: &Said<'_>, answers: &[Answer], by: &Teller) -> Vec<usize> {
        let same: Vec<_> = {
            let slot = self.of(said);
            slot.exact_indices(said.content)
                .into_iter()
                .map(|n| {
                    let p = &slot.places[n];
                    (
                        n + 1,
                        p.is_before(by),
                        p.is_in_trace_of(by),
                        p.after.clone(),
                    )
                })
                .collect()
        };
        let mut earlier = Vec::new();
        for (place, _, in_trace, after) in same.iter().filter(|(_, is_before, ..)| *is_before) {
            let id = said.key.strip_prefix("call:").unwrap_or_default();
            let key = format!("result:{id}@{place}");
            let results = self.of(&Said { key: &key, ..*said }).places.clone();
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
        self.of(&said).count_exact(content) > 0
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
        let slot = self.of(&said);
        let idx = slot.nth_exact(content, nth)?;
        let first = slot.places[idx].told_by.iter().map(|(t, _)| t.start).min();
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
        let mut calls = self.of(&said).places.iter().map(first_told);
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
        let places = &self.of(&said(&key)).places;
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
        let mut tellers = self.of(&said).places.iter().flat_map(|p| &p.told_by);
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
        let place = self.of(&said).places.first()?;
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
        let slot = self.of(said);
        if let Some(&own) = slot.by_teller.get(&(by.clone(), said.nth)) {
            return own + 1;
        }
        let Some(same) = slot.find_can_be_told(by, said) else {
            return self.add(said, Some(by), 0);
        };
        slot.tell(same, said, by);
        self.has_changed(said, same + 1)
    }

    // why: a call has one result, but the tool's span may write it in another form than the next call
    pub fn answered(&mut self, said: &Said<'_>, by: &Teller) -> usize {
        let key = (said.session.to_string(), said.key.to_string());
        self.promised.remove(&key);
        let slot = self.of(said);
        let is_told = |p: &Place| {
            !p.told_by.is_empty()
                && (p.told_by.iter().any(|(t, _)| t.kind == by.kind) || !p.is_in_trace_of(by))
        };
        let known = slot.first_exact(said.content);
        let Some(place) = known.or_else(|| slot.find_unanswered(by)) else {
            return self.add(said, Some(by), 0);
        };
        if is_told(&slot.places[place]) {
            return place + 1;
        }
        slot.tell(place, said, by);
        self.has_changed(said, place + 1)
    }

    fn add(&mut self, said: &Said<'_>, by: Option<&Teller>, said_before: u64) -> usize {
        let slot = self.of(said);
        let idx = slot.push(Place {
            told_by: by.map(|t| (t.clone(), said.nth)).into_iter().collect(),
            said_before,
            contents: said.content.map(str::to_string).into_iter().collect(),
            after: said.after.map(str::to_string).into_iter().collect(),
            older_name: None,
            is_older: false,
        });
        self.has_changed(said, idx + 1)
    }

    fn has_changed(&mut self, said: &Said<'_>, place: usize) -> usize {
        self.changed
            .insert((said.session.into(), said.key.into(), place));
        place
    }

    pub fn name(&mut self, said: &Said<'_>, place: usize) -> String {
        let known = self.of(said).places.get(place - 1);
        let older = known.and_then(|p| p.older_name.clone());
        older.unwrap_or_else(|| format!("{}:{place}", said.key))
    }

    fn of(&mut self, said: &Said<'_>) -> &mut SlotList {
        let (recall, cannot) = (&mut self.recall, &mut self.cannot_recall);
        let changed = &mut self.changed;
        let (unreadable, told) = (&mut self.unreadable, &mut self.told_unreadable);
        let key = (said.session.to_string(), said.key.to_string());
        self.known.entry(key).or_insert_with_key(|(session, key)| {
            let mut slot = SlotList::default();
            let Some(recall) = recall else {
                return slot;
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
            for place in places {
                slot.push(place);
            }
            slot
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

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::time::{Duration, Instant};

    // why: verbatim linear-scan reference to prove the indexed SlotList matches every edge case
    #[derive(Default)]
    struct LinearPlaces {
        known: HashMap<(String, String), Vec<Place>>,
        changed: BTreeSet<(String, String, usize)>,
        promised: HashMap<(String, String), Teller>,
    }

    impl LinearPlaces {
        fn seed(&mut self, session: &str, key: &str, rows: &[String]) {
            let places = rows
                .iter()
                .map(|r| read_place(r).unwrap_or_default())
                .collect();
            self.known
                .insert((session.to_string(), key.to_string()), places);
        }

        fn of(&mut self, said: &Said<'_>) -> &mut Vec<Place> {
            self.known
                .entry((said.session.to_string(), said.key.to_string()))
                .or_default()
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
            self.changed
                .insert((said.session.into(), said.key.into(), place));
            place
        }

        fn told(&mut self, said: &Said<'_>, by: &Teller) -> usize {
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
            self.changed
                .insert((said.session.into(), said.key.into(), same + 1));
            same + 1
        }

        fn repeated(&mut self, said: &Said<'_>, by: &Teller) -> usize {
            loop {
                let places = self.of(said).iter().enumerate();
                let mut same = places.filter(|(_, p)| p.has_exactly(said));
                if let Some((place, _)) = same.nth(said.nth - 1) {
                    return place + 1;
                }
                self.add(said, None, by.start);
            }
        }

        fn answered(&mut self, said: &Said<'_>, by: &Teller) -> usize {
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
            self.changed
                .insert((said.session.into(), said.key.into(), place + 1));
            place + 1
        }

        fn has(&mut self, session: &str, key: &str, content: Option<&str>) -> bool {
            let said = Said {
                session,
                key,
                content,
                nth: 1,
                after: None,
            };
            self.of(&said).iter().any(|p| p.has_exactly(&said))
        }

        fn find(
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

        fn take_changes(&mut self) -> Vec<Remembered> {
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
    }

    #[derive(Debug, Clone)]
    enum Op {
        Told {
            key: String,
            content: Option<String>,
            nth: usize,
            after: Option<String>,
            teller: Teller,
        },
        Repeated {
            key: String,
            content: Option<String>,
            nth: usize,
            after: Option<String>,
            teller: Teller,
        },
        Answered {
            key: String,
            content: Option<String>,
            nth: usize,
            after: Option<String>,
            teller: Teller,
        },
        Has {
            key: String,
            content: Option<String>,
        },
        Find {
            key: String,
            content: Option<String>,
            nth: usize,
        },
        TakeChanges,
    }

    fn arb_kind() -> impl Strategy<Value = Kind> {
        prop_oneof![
            Just(Kind::Agent),
            Just(Kind::Model),
            Just(Kind::Tool),
            Just(Kind::Event),
        ]
    }

    fn arb_teller() -> impl Strategy<Value = Teller> {
        (
            prop_oneof![Just(""), Just("t1"), Just("t2")],
            prop_oneof![Just(""), Just("s1"), Just("s2"), Just("s3")],
            prop_oneof![Just(""), Just("s1"), Just("s2"), Just("s3")],
            arb_kind(),
            0u64..=12,
            0u64..=8,
        )
            .prop_map(|(trace, span, parent, kind, start, len)| Teller {
                trace: trace.into(),
                span: span.into(),
                parent: parent.into(),
                kind,
                start,
                end: start + len,
            })
    }

    fn arb_content() -> impl Strategy<Value = Option<String>> {
        prop_oneof![
            Just(None),
            Just(Some(String::new())),
            Just(Some("a".into())),
            Just(Some("b".into())),
            Just(Some("c".into())),
        ]
    }

    fn arb_key() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("text:dup".into()),
            Just("call:c1".into()),
            Just("result:c1@1".into()),
        ]
    }

    fn arb_after() -> impl Strategy<Value = Option<String>> {
        prop_oneof![Just(None), Just(Some("p1".into())), Just(Some("p2".into()))]
    }

    fn arb_op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (
                arb_key(),
                arb_content(),
                1usize..=4,
                arb_after(),
                arb_teller()
            )
                .prop_map(|(key, content, nth, after, teller)| Op::Told {
                    key,
                    content,
                    nth,
                    after,
                    teller,
                }),
            (
                arb_key(),
                arb_content(),
                1usize..=5,
                arb_after(),
                arb_teller()
            )
                .prop_map(|(key, content, nth, after, teller)| Op::Repeated {
                    key,
                    content,
                    nth,
                    after,
                    teller,
                }),
            (
                arb_key(),
                arb_content(),
                1usize..=4,
                arb_after(),
                arb_teller()
            )
                .prop_map(|(key, content, nth, after, teller)| Op::Answered {
                    key,
                    content,
                    nth,
                    after,
                    teller,
                }),
            (arb_key(), arb_content()).prop_map(|(key, content)| Op::Has { key, content }),
            (arb_key(), arb_content(), 1usize..=5).prop_map(|(key, content, nth)| Op::Find {
                key,
                content,
                nth
            }),
            Just(Op::TakeChanges),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn indexed_places_matches_linear_scan(
            seed_legacy in any::<bool>(),
            ops in prop::collection::vec(arb_op(), 1..=60),
        ) {
            let mut fast = Places::default();
            let mut slow = LinearPlaces::default();
            if seed_legacy {
                let rows = vec![
                    r#"{"told_by":[],"said_before":7,"content":""}"#.to_string(),
                    r#"{"told_by":[],"said_before":3,"contents":["a"]}"#.to_string(),
                    "not-json".to_string(),
                ];
                let rows_for_recall = rows.clone();
                fast.start(Box::new(move |session, key| {
                    if session == "s" && key == "call:c1" {
                        Some(rows_for_recall.clone())
                    } else {
                        Some(Vec::new())
                    }
                }));
                slow.seed("s", "call:c1", &rows);
            }

            for op in ops {
                match op {
                    Op::Told { key, content, nth, after, teller } => {
                        let said = Said {
                            session: "s",
                            key: &key,
                            content: content.as_deref(),
                            nth,
                            after: after.as_deref(),
                        };
                        prop_assert_eq!(fast.told(&said, &teller), slow.told(&said, &teller));
                    }
                    Op::Repeated { key, content, nth, after, teller } => {
                        let said = Said {
                            session: "s",
                            key: &key,
                            content: content.as_deref(),
                            nth,
                            after: after.as_deref(),
                        };
                        prop_assert_eq!(fast.repeated(&said, &teller), slow.repeated(&said, &teller));
                    }
                    Op::Answered { key, content, nth, after, teller } => {
                        let said = Said {
                            session: "s",
                            key: &key,
                            content: content.as_deref(),
                            nth,
                            after: after.as_deref(),
                        };
                        prop_assert_eq!(fast.answered(&said, &teller), slow.answered(&said, &teller));
                    }
                    Op::Has { key, content } => {
                        prop_assert_eq!(
                            fast.has("s", &key, content.as_deref()),
                            slow.has("s", &key, content.as_deref())
                        );
                    }
                    Op::Find { key, content, nth } => {
                        prop_assert_eq!(
                            fast.find("s", &key, content.as_deref(), nth),
                            slow.find("s", &key, content.as_deref(), nth)
                        );
                    }
                    Op::TakeChanges => {
                        prop_assert_eq!(fast.take_changes(), slow.take_changes());
                    }
                }
            }
            prop_assert_eq!(fast.take_changes(), slow.take_changes());
        }
    }

    #[test]
    fn repeated_messages_and_reused_call_ids_stay_fast_at_8000_entries() {
        const N: usize = 8_000;
        let started = Instant::now();

        // 1) 8,000 identical text messages across separate traces
        let mut places = Places::default();
        for i in 0..N {
            let by = Teller {
                trace: format!("tr-{i}"),
                span: format!("sp-{i}"),
                parent: String::new(),
                kind: Kind::Model,
                start: i as u64 + 1,
                end: i as u64 + 2,
            };
            let said = Said {
                session: "s1",
                key: "text:dup",
                content: None,
                nth: 1,
                after: None,
            };
            assert_eq!(places.told(&said, &by), i + 1);
        }

        // 2) 8,000 repeated history entries with increasing said_before, then a late told()
        let mut places = Places::default();
        for i in 1..=N {
            let by = Teller {
                trace: "tr-hist".into(),
                span: "sp-hist".into(),
                parent: String::new(),
                kind: Kind::Model,
                start: i as u64,
                end: i as u64 + 1,
            };
            let said = Said {
                session: "s2",
                key: "call:c1",
                content: Some("same"),
                nth: i,
                after: None,
            };
            assert_eq!(places.repeated(&said, &by), i);
        }
        let late = Teller {
            trace: "tr-late".into(),
            span: "sp-late".into(),
            parent: String::new(),
            kind: Kind::Event,
            start: 5_000,
            end: 5_001,
        };
        let said = Said {
            session: "s2",
            key: "call:c1",
            content: Some("same"),
            nth: 1,
            after: None,
        };
        // why: first untold entry with said_before > 5000 is the 5001st place
        assert_eq!(places.told(&said, &late), 5_001);

        // 3) 8,000 calls reusing one id with distinct content hashes, told by Agent then Model in reverse
        let mut places = Places::default();
        for i in 0..N {
            let content = format!("h-{i}");
            let by = Teller {
                trace: format!("ta-{i}"),
                span: format!("sa-{i}"),
                parent: String::new(),
                kind: Kind::Agent,
                start: i as u64 + 1,
                end: i as u64 + 10,
            };
            let said = Said {
                session: "s3",
                key: "call:shared",
                content: Some(&content),
                nth: 1,
                after: None,
            };
            assert_eq!(places.told(&said, &by), i + 1);
        }
        for i in (0..N).rev() {
            let content = format!("h-{i}");
            let by = Teller {
                trace: format!("tm-{i}"),
                span: format!("sm-{i}"),
                parent: String::new(),
                kind: Kind::Model,
                start: i as u64 + 2,
                end: i as u64 + 5,
            };
            let said = Said {
                session: "s3",
                key: "call:shared",
                content: Some(&content),
                nth: 1,
                after: None,
            };
            assert_eq!(places.told(&said, &by), i + 1);
        }

        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "8,000-entry OTLP place operations took {elapsed:?}, expected linear/log time"
        );
    }
}
