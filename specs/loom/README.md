# Loom models of the locks

[Loom](https://github.com/tokio-rs/loom) runs a small model again and again, with the threads in a different order each time.

| Model | Stands for | Checks |
|---|---|---|
| `tests/reader_pool.rs` | the SQLite readers in `crates/tapekeep-store/src/sqlite.rs` | never more than four connections; a slot comes back after every kind of error; every waiting reader gets its turn |
| `tests/otlp_receiver.rs` | the locks in `crates/tapekeep-cli/src/otlp_rx.rs` and `json_import.rs` | no order of taking the locks blocks forever; no message is lost or stored twice; new settings take effect |

Run them after a change to one of these files:

```sh
cargo test --release --locked --manifest-path specs/loom/Cargo.toml --target-dir target/loom
```

- The models are copies of the locking, not the code itself. SQLite, Tokio and the file lock between two processes are not checked. To check the real threaded code under ThreadSanitizer, run `bash tests/tsan-check.sh`.
- One test per model compares the lines that take locks in the real code with a list. If it fails, compare the model with the new code, correct it, and then the list.
- The tests named `broken_by_...` contain a fault on purpose. Another test runs each of them and expects Loom to find it.
- Three models are too large to try every order each time, so Loom stops a thread in the middle at most two or three times: five readers with four slots, three readers with two slots, and three requests at once. `LOOM_ALL_ORDERS=1` in front of the command lifts the limit for the last two. That takes a few minutes.
