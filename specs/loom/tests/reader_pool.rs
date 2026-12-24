// why: stands for `Readers`, `open_reader` and `SqliteStore::read` in `crates/tapekeep-store/src/sqlite.rs`

use std::collections::VecDeque;
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;
use tapekeep_loom_models::{fails_with, lines_with, switches};

// why: stands for `tokio::sync::Semaphore`, where whoever waits longest gets the next free slot
struct Slots {
    state: Mutex<Free>,
    changed: Condvar,
}

struct Free {
    slots: usize,
    waiting: VecDeque<usize>,
    next_ticket: usize,
}

struct Slot<'a>(&'a Slots);

impl Slots {
    fn new(slots: usize) -> Self {
        let state = Mutex::new(Free {
            slots,
            waiting: VecDeque::new(),
            next_ticket: 0,
        });
        Self {
            state,
            changed: Condvar::new(),
        }
    }

    fn acquire(&self) -> Slot<'_> {
        let mut state = self.state.lock().unwrap();
        if state.slots > 0 {
            state.slots -= 1;
            return Slot(self);
        }
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        state.waiting.push_back(ticket);
        while state.waiting.contains(&ticket) {
            state = self.changed.wait(state).unwrap();
        }
        Slot(self)
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        // why: like Tokio's, a slot goes straight to whoever waits, so nobody can take it on the way
        if state.waiting.pop_front().is_none() {
            state.slots += 1;
        }
        self.0.changed.notify_all();
    }
}

struct Connection(std::sync::Arc<AtomicUsize>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Read {
    Works,
    CannotOpen,
    CannotBegin,
    QueryFails,
    Panics,
}

#[derive(Clone, Copy, PartialEq)]
enum Code {
    AsItIs,
    SlotBackBeforeConnection,
    SlotKeptAfterError,
}

struct Readers {
    idle: Mutex<Vec<Connection>>,
    slots: Slots,
    max: usize,
    open: std::sync::Arc<AtomicUsize>,
}

impl Readers {
    fn new(max: usize) -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
            slots: Slots::new(max),
            max,
            open: std::sync::Arc::default(),
        }
    }

    fn open_reader(&self, read: Read) -> Result<Connection, ()> {
        if read == Read::CannotOpen {
            return Err(());
        }
        let open = self.open.fetch_add(1, SeqCst) + 1;
        assert!(open <= self.max, "too many open connections: {open}");
        Ok(Connection(std::sync::Arc::clone(&self.open)))
    }

    fn read(&self, read: Read, code: Code) -> Result<(), ()> {
        let slot = self.slots.acquire();
        if code == Code::SlotKeptAfterError && read != Read::Works {
            mem::forget(slot);
            return Err(());
        }
        let mut slot = Some(slot);
        let idle = self.idle.lock().unwrap().pop();
        let conn = match idle {
            Some(conn) => conn,
            None => self.open_reader(read)?,
        };
        if read == Read::CannotBegin {
            return Err(());
        }
        if read == Read::Panics {
            resume_unwind(Box::new(()));
        }
        let out = if read == Read::QueryFails {
            Err(())
        } else {
            Ok(())
        };
        if code == Code::SlotBackBeforeConnection {
            slot = None;
        }
        self.idle.lock().unwrap().push(conn);
        drop(slot);
        out
    }
}

// why: Loom reports a deadlock when a reader waits for a slot and nobody is left to give it one
fn check(max: usize, reads: &'static [Read], code: Code, preemptions: Option<usize>) {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = preemptions;
    model.check(move || {
        let readers = Arc::new(Readers::new(max));
        let run = move |readers: &Readers, read: Read| {
            // why: Tokio's blocking threads catch a panic too
            let done = catch_unwind(AssertUnwindSafe(|| readers.read(read, code)));
            assert_eq!(done.is_err(), read == Read::Panics);
            if read == Read::Works {
                assert!(matches!(done, Ok(Ok(()))), "a reader got no turn");
            }
        };
        let others: Vec<_> = reads[1..]
            .iter()
            .map(|read| {
                let (readers, read) = (Arc::clone(&readers), *read);
                thread::spawn(move || run(&readers, read))
            })
            .collect();
        run(&readers, reads[0]);
        for other in others {
            other.join().unwrap();
        }
        assert_eq!(readers.slots.state.lock().unwrap().slots, max);
        let idle = readers.idle.lock().unwrap().len();
        assert_eq!(idle, readers.open.load(SeqCst));
    });
}

#[test]
fn readers_wait_for_the_only_slot() {
    check(1, &[Read::Works; 3], Code::AsItIs, None);
}

#[test]
fn a_slot_comes_back_after_every_kind_of_error() {
    check(1, &[Read::CannotOpen, Read::Works], Code::AsItIs, None);
    check(1, &[Read::CannotBegin, Read::Works], Code::AsItIs, None);
    check(1, &[Read::QueryFails, Read::Works], Code::AsItIs, None);
    check(1, &[Read::Panics, Read::Works], Code::AsItIs, None);
}

#[test]
fn errors_and_good_reads_share_two_slots() {
    let reads = &[Read::Works, Read::CannotBegin, Read::Works];
    check(2, reads, Code::AsItIs, switches(3));
}

#[test]
fn five_readers_share_the_four_slots_of_the_real_pool() {
    check(4, &[Read::Works; 5], Code::AsItIs, Some(2));
}

#[test]
fn the_model_notices_a_slot_given_back_too_early() {
    fails_with(
        "broken_by_a_slot_given_back_too_early",
        "too many open connections",
    );
}

#[test]
#[ignore = "fails on purpose, and the test above expects that"]
fn broken_by_a_slot_given_back_too_early() {
    let code = Code::SlotBackBeforeConnection;
    check(1, &[Read::Works; 2], code, None);
}

#[test]
fn the_model_notices_a_slot_that_never_comes_back() {
    fails_with("broken_by_a_slot_that_never_comes_back", "deadlock");
}

#[test]
#[ignore = "fails on purpose, and the test above expects that"]
fn broken_by_a_slot_that_never_comes_back() {
    let code = Code::SlotKeptAfterError;
    check(1, &[Read::QueryFails, Read::Works], code, None);
}

#[test]
fn the_code_is_still_the_one_this_model_stands_for() {
    let file = "crates/tapekeep-store/src/sqlite.rs";
    let part = ("const MAX_READERS", "fn open_reader");
    let mut lines = lines_with(file, part, &["MAX_READERS", "slots", "idle"]);
    let part = ("async fn read<T, F>", "\nfn append_audit_in_tx");
    let words = ["slot", "idle", "?;", "push(", "f(&snapshot)", "drop("];
    lines.extend(lines_with(file, part, &words));
    let known = [
        "const MAX_READERS: usize = 4;",
        "idle: Mutex<Vec<Connection>>,",
        "slots: Arc<tokio::sync::Semaphore>,",
        "idle: Mutex::default(),",
        "slots: Arc::new(tokio::sync::Semaphore::new(MAX_READERS)),",
        "let slot = Arc::clone(&self.readers.slots)",
        r#".map_err(|e| StoreError::Postgres(format!("reader pool closed: {e}")))?;"#,
        "let _slot = slot;",
        "let idle = readers.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();",
        "let mut conn = match idle {",
        "let snapshot = conn.transaction()?;",
        "let out = f(&snapshot);",
        "drop(snapshot);",
        ".idle",
        ".push(conn);",
    ];
    assert_eq!(
        lines, known,
        "the locks changed: compare this model with them, then correct it and this list"
    );
}
