// why: stands for `OtlpReceiver` in `crates/tapekeep-cli/src/otlp_rx.rs` and `ImportTarget` in `json_import.rs`; functions of the same name take the same locks in the same order

use loom::sync::{Arc, Mutex, MutexGuard};
use loom::thread;
use tapekeep_loom_models::{fails_with, lines_with, switches};

const OLD: &str = "old server";
const NEW: &str = "new server";

#[derive(Clone, Copy, PartialEq)]
enum Code {
    AsItIs,
    MemoryLockedDuringTheTurn,
    MemoryLetGoInTheMiddle,
    TakeOverWithoutMemoryLock,
}

#[derive(Default)]
struct Memory {
    waiting: Vec<u32>,
    saved: Vec<u32>,
    // why: remembers which server was active when each waiting message arrived
    arrived_for: Vec<(&'static str, u32)>,
}

#[derive(Default)]
struct Queue {
    stored: Vec<(&'static str, u32)>,
    refusals_left: usize,
}

struct Receiver {
    settings: Mutex<&'static str>,
    queue: Mutex<Queue>,
    memory: Mutex<Memory>,
    logged: Mutex<Vec<u32>>,
    // why: stands for the lock on the file `import.lock`
    import_lock: Mutex<()>,
    code: Code,
}

fn locked<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap()
}

// why: a cut message waits in memory until its second half comes
#[derive(Clone, Copy)]
enum Request {
    Whole(u32),
    Cut(u32),
    Nothing,
}

impl Receiver {
    fn new(code: Code, refusals_left: usize) -> Self {
        Self {
            settings: Mutex::new(OLD),
            queue: Mutex::new(Queue {
                refusals_left,
                ..Queue::default()
            }),
            memory: Mutex::default(),
            logged: Mutex::default(),
            import_lock: Mutex::new(()),
            code,
        }
    }

    fn settings(&self) -> &'static str {
        *locked(&self.settings)
    }

    fn turn(&self) -> MutexGuard<'_, ()> {
        let queue = locked(&self.queue);
        drop(queue);
        locked(&self.import_lock)
    }

    fn recall(&self) {
        drop(locked(&self.queue));
    }

    fn log_check(&self, message: u32) {
        if locked(&self.logged).contains(&message) {
            return;
        }
        drop(locked(&self.queue));
        drop(locked(&self.settings));
        locked(&self.logged).push(message);
    }

    fn queue(&self, server: &'static str, messages: &[u32]) -> Result<(), ()> {
        if messages.is_empty() {
            return Ok(());
        }
        let mut queue = locked(&self.queue);
        if queue.refusals_left > 0 {
            queue.refusals_left -= 1;
            return Err(());
        }
        queue.stored.extend(messages.iter().map(|m| (server, *m)));
        Ok(())
    }

    fn count_older(&self) {
        drop(locked(&self.queue));
    }

    fn store_lines(&self, message: u32) -> Result<(), ()> {
        let server = self.settings();
        let turn = self.turn();
        self.recall();
        let stored = self.queue(server, &[message]);
        if self.code == Code::MemoryLockedDuringTheTurn {
            drop(locked(&self.memory));
        }
        drop(turn);
        stored?;
        self.count_older();
        drop(locked(&self.memory));
        Ok(())
    }

    fn store_waiting(&self) -> Result<(), ()> {
        let mut memory = locked(&self.memory);
        if !memory.waiting.is_empty() {
            self.store_what_locked(&mut memory, Request::Nothing, true, None)?;
        }
        Ok(())
    }

    fn store_what(&self, request: Request, add_waiting: bool) -> Result<(), ()> {
        let mut memory = locked(&self.memory);
        let mut too_early = None;
        if self.code == Code::MemoryLetGoInTheMiddle {
            too_early = Some(memory.waiting.clone());
            drop(memory);
            memory = locked(&self.memory);
        }
        self.store_what_locked(&mut memory, request, add_waiting, too_early)
    }

    fn store_what_locked(
        &self,
        memory: &mut MutexGuard<'_, Memory>,
        request: Request,
        add_waiting: bool,
        too_early: Option<Vec<u32>>,
    ) -> Result<(), ()> {
        let server = self.settings();
        let turn = self.turn();
        let taken = std::mem::take(&mut memory.waiting);
        let mut lines = too_early.unwrap_or(taken);
        self.recall();
        let waiting = lines.clone();
        let mut events = Vec::new();
        match request {
            Request::Whole(message) => {
                self.log_check(message);
                events.push(message);
                memory.arrived_for.push((server, message));
            }
            Request::Cut(message) => {
                lines.push(message);
                memory.arrived_for.push((server, message));
            }
            Request::Nothing => {}
        }
        if add_waiting {
            events.append(&mut lines);
        }
        events.retain(|e| !memory.saved.contains(e));
        let new = self.queue(server, &events);
        memory.waiting = lines;
        if new.is_err() {
            memory.waiting = waiting;
        }
        new?;
        memory.saved.extend(events);
        self.count_older();
        drop(turn);
        Ok(())
    }

    fn take_over(&self, server: &'static str) {
        if self.code == Code::TakeOverWithoutMemoryLock {
            if self.settings() != server {
                let _ = self.store_waiting();
            }
            *locked(&self.settings) = server;
            return;
        }
        let mut memory = locked(&self.memory);
        if self.settings() != server && !memory.waiting.is_empty() {
            let _ = self.store_what_locked(&mut memory, Request::Nothing, true, None);
        }
        *locked(&self.settings) = server;
    }

    fn stored(&self) -> Vec<u32> {
        let mut stored: Vec<_> = locked(&self.queue).stored.iter().map(|s| s.1).collect();
        stored.sort_unstable();
        stored
    }
}

type Task = fn(&Receiver);

// why: what is left waiting at the end is stored, as `Serving::stop` does
fn check((code, refusals): (Code, usize), before: Task, tasks: &'static [Task], after: Task) {
    let mut model = loom::model::Builder::new();
    if tasks.len() > 2 {
        model.preemption_bound = switches(3);
    }
    model.check(move || {
        let receiver = Arc::new(Receiver::new(code, refusals));
        before(&receiver);
        let others: Vec<_> = tasks[1..]
            .iter()
            .map(|task| {
                let receiver = Arc::clone(&receiver);
                thread::spawn(move || task(&receiver))
            })
            .collect();
        tasks[0](&receiver);
        for other in others {
            other.join().unwrap();
        }
        receiver.store_waiting().unwrap();
        after(&receiver);
    });
}

const AS_IT_IS: (Code, usize) = (Code::AsItIs, 0);

#[test]
fn requests_and_new_settings_do_not_block_each_other() {
    let tasks: &[Task] = &[
        |r| r.store_what(Request::Whole(1), false).unwrap(),
        |r| r.store_lines(2).unwrap(),
        |r| r.take_over(NEW),
    ];
    check(
        AS_IT_IS,
        |_| (),
        tasks,
        |r| {
            assert_eq!(r.stored(), [1, 2]);
            assert_eq!(r.settings(), NEW);
        },
    );
}

#[test]
fn two_requests_and_the_timer_lose_no_message() {
    let tasks: &[Task] = &[
        |r| r.store_what(Request::Cut(1), false).unwrap(),
        |r| r.store_what(Request::Cut(2), false).unwrap(),
        |r| r.store_waiting().unwrap(),
    ];
    check(
        AS_IT_IS,
        |_| (),
        tasks,
        |r| {
            assert_eq!(r.stored(), [1, 2]);
        },
    );
}

#[test]
fn a_message_sent_twice_is_stored_once() {
    let tasks: &[Task] = &[
        |r| r.store_what(Request::Whole(1), false).unwrap(),
        |r| r.store_what(Request::Whole(1), false).unwrap(),
    ];
    check(
        AS_IT_IS,
        |_| (),
        tasks,
        |r| {
            assert_eq!(r.stored(), [1]);
        },
    );
}

#[test]
fn what_waited_before_new_settings_goes_to_the_old_server() {
    let before: Task = |r| r.store_what(Request::Cut(1), false).unwrap();
    let tasks: &[Task] = &[
        |r| r.take_over(NEW),
        |r| r.store_what(Request::Whole(2), false).unwrap(),
    ];
    check(AS_IT_IS, before, tasks, |r| {
        assert_eq!(r.stored(), [1, 2]);
        assert!(locked(&r.queue).stored.contains(&(OLD, 1)));
    });
}

#[test]
fn a_cut_message_racing_with_new_settings_goes_to_the_server_it_saw() {
    let before: Task = |r| r.store_what(Request::Cut(1), false).unwrap();
    let tasks: &[Task] = &[
        |r| r.take_over(NEW),
        |r| r.store_what(Request::Cut(2), false).unwrap(),
    ];
    check(AS_IT_IS, before, tasks, |r| {
        let mut stored = locked(&r.queue).stored.clone();
        let mut arrived = locked(&r.memory).arrived_for.clone();
        stored.sort_unstable();
        arrived.sort_unstable();
        assert_eq!(stored, arrived, "a message crossed the server change");
    });
}

#[test]
fn the_model_notices_a_cut_message_crossing_a_server_change() {
    fails_with(
        "broken_by_take_over_without_memory_lock",
        "a message crossed the server change",
    );
}

#[test]
#[ignore = "fails on purpose, and the test above expects that"]
fn broken_by_take_over_without_memory_lock() {
    let before: Task = |r| r.store_what(Request::Cut(1), false).unwrap();
    let tasks: &[Task] = &[
        |r| r.take_over(NEW),
        |r| r.store_what(Request::Cut(2), false).unwrap(),
    ];
    check((Code::TakeOverWithoutMemoryLock, 0), before, tasks, |r| {
        let mut stored = locked(&r.queue).stored.clone();
        let mut arrived = locked(&r.memory).arrived_for.clone();
        stored.sort_unstable();
        arrived.sort_unstable();
        assert_eq!(stored, arrived, "a message crossed the server change");
    });
}

#[test]
fn what_waits_is_kept_when_the_queue_refuses_it() {
    let before: Task = |r| r.store_what(Request::Cut(1), false).unwrap();
    let tasks: &[Task] = &[
        |r| {
            let _ = r.store_waiting();
        },
        |r| while r.store_what(Request::Whole(2), false).is_err() {},
    ];
    check((Code::AsItIs, 1), before, tasks, |r| {
        assert_eq!(r.stored(), [1, 2]);
    });
}

#[test]
fn the_model_notices_locks_taken_in_two_orders() {
    fails_with("broken_by_locks_taken_in_two_orders", "deadlock");
}

#[test]
#[ignore = "fails on purpose, and the test above expects that"]
fn broken_by_locks_taken_in_two_orders() {
    let tasks: &[Task] = &[
        |r| r.store_what(Request::Whole(1), false).unwrap(),
        |r| r.store_lines(2).unwrap(),
    ];
    let code = (Code::MemoryLockedDuringTheTurn, 0);
    check(code, |_| (), tasks, |_| ());
}

#[test]
fn the_model_notices_a_lost_update() {
    fails_with("broken_by_a_lost_update", "a message is lost");
}

#[test]
#[ignore = "fails on purpose, and the test above expects that"]
fn broken_by_a_lost_update() {
    let tasks: &[Task] = &[
        |r| r.store_what(Request::Cut(1), false).unwrap(),
        |r| r.store_what(Request::Cut(2), false).unwrap(),
    ];
    let code = (Code::MemoryLetGoInTheMiddle, 0);
    check(
        code,
        |_| (),
        tasks,
        |r| {
            assert_eq!(r.stored(), [1, 2], "a message is lost");
        },
    );
}

#[test]
fn the_code_is_still_the_one_this_model_stands_for() {
    let receiver = lines_with(
        "crates/tapekeep-cli/src/otlp_rx.rs",
        ("pub struct OtlpReceiver", "#[cfg(test)]"),
        &[
            "Mutex<",
            "locked(",
            ".turn()",
            "self.settings()",
            "&mut memory.lines",
            "memory.lines =",
        ],
    );
    assert_eq!(
        receiver,
        [
            "pub queue: Arc<Mutex<Queue>>,",
            "pub memory: Arc<Mutex<Memory>>,",
            "pub type SharedSettings = Arc<Mutex<CaptureSettings>>;",
            "logged: Arc<Mutex<HashSet<String>>>,",
            "pub(crate) fn locked<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {",
            "let mut memory = locked(&self.memory);",
            "let now = self.settings();",
            "self.store_what_locked(&mut memory, |lines| lines.add_waiting(Duration::ZERO))",
            "*locked(&self.settings) = settings;",
            "locked(&self.settings).clone()",
            "let settings = self.settings();",
            "self.tell_what_stays_here(&mut locked(&self.memory), &outcome);",
            "let mut memory = locked(&self.memory);",
            "self.store_what_locked(&mut memory, |lines| lines.add_waiting(age))?;",
            "let mut memory = locked(&self.memory);",
            "self.store_what_locked(&mut memory, add)",
            "fn store_what_locked(",
            "let settings = self.settings();",
            "let _turn = target.turn()?;",
            "lines.otlp = std::mem::take(&mut memory.lines);",
            "memory.lines = std::mem::take(&mut lines.otlp);",
            "let state_dir = locked(&self.queue).state_dir().to_path_buf();",
            "fn log_check(&self, namespace: &str, logged: Arc<Mutex<HashSet<String>>>) -> HasLog {",
            "if locked(&logged).contains(&uid) {",
            "if let Ok(true) = locked(&receiver.queue).has_import(&uid) {",
            "let discovery = locked(&receiver.settings).discovery.clone();",
            "locked(&logged).insert(uid);",
        ]
    );
    let import = lines_with(
        "crates/tapekeep-cli/src/json_import.rs",
        ("pub fn import_lines", "impl ImportReport"),
        &[".lock()", ".turn()", "drop("],
    );
    assert_eq!(
        import,
        [
            "let _turn = target.turn()?;",
            "let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());",
            "drop(queue);",
            "turn.lock()?;",
            "let queue = queue.lock().unwrap_or_else(|e| e.into_inner());",
            "let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());",
        ]
    );
}
