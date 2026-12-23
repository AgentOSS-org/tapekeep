use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub(crate) type Call = (String, String);

// why: a sender can cut a call's history over two requests, and only the next one shows what is new
#[derive(Debug, Default, Clone)]
pub struct Waiting(HashMap<Call, (Instant, Value)>);

impl Waiting {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn has_older(&self, age: Duration) -> bool {
        self.0.values().any(|(since, _)| since.elapsed() >= age)
    }

    pub fn take_older(&mut self, age: Duration) -> Vec<Value> {
        let old = self.0.extract_if(|_, (since, _)| since.elapsed() >= age);
        old.map(|(_, (_, group))| group).collect()
    }

    pub fn hold(&mut self, call: Call, group: &Value, nths: &[usize]) {
        let mut nth = 0;
        let mut scopes = Vec::new();
        for scope in list(group, "scopeLogs") {
            let mut kept = Vec::new();
            for record in list(scope, "logRecords") {
                if nths.contains(&nth) {
                    kept.push(record.clone());
                }
                nth += 1;
            }
            if !kept.is_empty() {
                scopes.push(json!({ "scope": scope["scope"], "logRecords": kept }));
            }
        }
        let group = json!({ "resource": group["resource"], "scopeLogs": scopes });
        self.0.insert(call, (Instant::now(), group));
    }

    pub fn join(&mut self, doc: &mut Value) -> HashSet<Call> {
        let mut joined = HashSet::new();
        for group in list_mut(doc, "resourceLogs") {
            for scope in list_mut(group, "scopeLogs") {
                let Some(records) = scope.get_mut("logRecords").and_then(Value::as_array_mut)
                else {
                    continue;
                };
                let mut n = 0;
                while let Some(record) = records.get(n) {
                    let call = call_of(record);
                    if let Some((_, group)) = self.0.remove(&call) {
                        let scopes = list(&group, "scopeLogs");
                        let earlier = scopes.flat_map(|s| list(s, "logRecords"));
                        let earlier = earlier.filter(|r| !records.contains(r)).cloned();
                        let earlier: Vec<_> = earlier.collect();
                        n += earlier.len();
                        let at = n - earlier.len();
                        records.splice(at..at, earlier);
                        joined.insert(call);
                    }
                    n += 1;
                }
            }
        }
        joined
    }
}

fn call_of(record: &Value) -> Call {
    let id = |key: &str| record[key].as_str().unwrap_or_default().to_string();
    (id("traceId"), id("spanId"))
}

fn list<'v>(holder: &'v Value, key: &str) -> impl Iterator<Item = &'v Value> + use<'v> {
    let items = holder.get(key).and_then(Value::as_array);
    items.into_iter().flatten()
}

fn list_mut<'v>(holder: &'v mut Value, key: &str) -> impl Iterator<Item = &'v mut Value> + use<'v> {
    let items = holder.get_mut(key).and_then(Value::as_array_mut);
    items.into_iter().flatten()
}
