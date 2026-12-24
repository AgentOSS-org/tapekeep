# Scripts

Benchmark and code-audit scripts for Tapekeep:

| Script | Purpose |
|---|---|
| `bench.sh` | Reproducible offline benchmark measuring stripped release binary sizes, CLI `--help` p50/p95 latency, and how many events per second the CLI reads, redacts and queues (50,000 made-up events, three runs). Close other programs first, or the numbers come out too low. |
| `ast-callgraph-audit.py` | Indexes the Rust call graph into SQLite and lists every sink that an HTTP route can reach without a validator. |

## Benchmarks of single stages

`bench.sh` shows whether Tapekeep got slower. These show which stage did: `redact`, `parse` or `queue`.
They use made-up data and the optimisation settings of the released programs.

Save a baseline before your change, and compare with it afterwards:

```sh
cargo bench --locked -p tapekeep-harnesses --bench '*' -- --save-baseline before
cargo bench --locked -p tapekeep-harnesses --bench '*' -- --baseline before
```

- Close other programs first. Speeds from a busy computer mean nothing.
- For one stage, write `--bench redact` instead of `--bench '*'`. For some of its benchmarks, add a part of their name at the end.
- `queue` waits for the disk. On Linux, `TMPDIR=/dev/shm` in front of both commands leaves the disk out.
- `cargo test` runs every benchmark once without measuring, so CI notices when one no longer works.
