# Scripts

Benchmark and code-audit scripts for Tapekeep:

| Script | Purpose |
|---|---|
| `bench.sh` | Reproducible offline benchmark measuring stripped release binary sizes, CLI `--help` p50/p95 latency, and how many events per second the CLI reads, redacts and queues (50,000 made-up events, three runs). Close other programs first, or the numbers come out too low. |
| `ast-callgraph-audit.py` | Indexes the Rust call graph into SQLite and lists every sink that an HTTP route can reach without a validator. |
