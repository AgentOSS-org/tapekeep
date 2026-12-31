# Give feedback on Tapekeep

**We are not taking pull requests from outside yet.**
[Open an issue](https://github.com/AgentOSS-org/tapekeep/issues/new/choose) for a bug, feature request or a coding tool you would like Tapekeep to support.
You can report a problem without signing anything.

- For a bug, include the Tapekeep version, operating system, steps to reproduce, expected result and actual result.
- For a feature, explain what you were trying to do and where you got stuck.
- For a new coding tool, include its name, version and a link to its public documentation.

Use made-up examples. Remove credentials, private paths and real session content before posting.
Send security reports [privately](SECURITY.md).

## External contributions

**External code and documentation contributions are closed for now.**
Please hold off on writing a patch for us. We are also leaving code, diffs and replacement
documentation submitted in issues or comments out of the project.

We will announce when we open pull requests and publish the
[Contributor License Agreement](CLA.md). Signing it will be required before we accept an external change.

## License

The collector, redactor, spooler, SQLite and PostgreSQL archive, VPC authentication,
exports and read-only MCP remain available under [Apache 2.0](LICENSE).

## Maintainer workflow

These instructions are for repository collaborators. Keep changes from outside contributors
out of this release, including patches received privately or through forks.

<details>
<summary>Set up a checkout and run the maintainer checks</summary>

### Local development

1. Install the pinned Rust toolchain (`rust-toolchain.toml`) and the Node.js version in [`.node-version`](.node-version).
2. Enable the repository commit-message hook. It refuses a message that is not in
   the form below, and shows why. It needs Python 3.8 or newer:
   ```sh
   git config core.hooksPath .githooks
   ```
   You may use AI tools, but never list one as an author or co-author. The
   public repository refuses such a commit.
3. Run the local checks before pushing:
   ```sh
   cargo fetch --locked
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --locked --offline -- -D warnings
   cargo test --workspace --locked --offline
   ./tests/gates.sh
   ```

### Release notes

Add a line for users under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md), in the same pull request as the change. If nobody can notice the change, add the label `no-changelog` to the pull request instead. CI asks for one of the two.

### Tests with random input

Some tests make up new input on every run ([proptest](https://docs.rs/proptest)). They try few cases by default.
Before a release, or after a change to the upload queue, the log readers, the stores or quoting, try more:

```sh
PROPTEST_CASES=500 cargo test --locked --offline -p tapekeep-spool -p tapekeep-store -p tapekeep-harnesses -p tapekeep-cli
```

A failure prints the shortest input it found and saves it in a `proptest-regressions` file near the test.
Commit that file with the fix: later runs try the saved cases first. The input is made up, never from a real session.

### Fuzz the log readers

This feeds one reader changed inputs for five minutes and stops at the first panic, hang (5 seconds for one input) or use of more than 1 GB of memory:

```sh
bash fuzz/run.sh claude_code
```

- **Other targets:** codex, pi, json_lines, cursor, gemini, goose, goose_jsonl. A number after the target sets the seconds.
- **Needed once:** `rustup toolchain install nightly` and `cargo +nightly install cargo-fuzz --locked`. The first build takes some minutes.
- **After a find:** the input is in `fuzz/artifacts/<target>/`. Shorten it, add it to `inputs_that_stopped_a_reader_are_read` in `crates/tapekeep-harnesses/src/parsers.rs`, and fix the reader.
- **Starting inputs:** `fuzz/seeds/`. Use made-up sessions only, never a real one.

### Would the tests notice a mistake?

[cargo-mutants](https://mutants.rs) makes one small mistake at a time in the code and runs the tests on it. A mistake that no test notices is reported as `MISSED`. So far this covers `tapekeep-redact` only, because a weak test there could let a secret into the archive. It is a report and blocks nothing.

```sh
cargo install cargo-mutants --version 27.1.0 --locked

# only what your branch changed
PROPTEST_CASES=4 cargo mutants --config crates/tapekeep-redact/mutants.toml --in-diff <(git diff --merge-base origin/develop)

# everything, about 600 mistakes. --shard 0/4 to 3/4 runs it in four parts
PROPTEST_CASES=4 cargo mutants --config crates/tapekeep-redact/mutants.toml -j4
```

With few random cases, a mistake counts as noticed only if a fixed test notices it, not by luck. For each `MISSED` line, add a test that fails with that mistake, or add the mistake to [`crates/tapekeep-redact/mutants.toml`](crates/tapekeep-redact/mutants.toml) with one line that says why it makes no difference. If one shows a way for a secret to get through, keep it out of commits and issues and follow [SECURITY.md](SECURITY.md).

The property tests save a case that failed in a `.regressions` file next to the test. Commit it, so that later runs try it again. For a longer search: `PROPTEST_CASES=20000 cargo test -p tapekeep-redact --test proptest_redact`.

### ThreadSanitizer over the concurrency tests

This builds and runs the threaded tests (SQLite reader pool, sign-in rate limiter, OTLP receiver, and CLI fan-outs) under ThreadSanitizer with `-Zbuild-std`, alongside the Loom models in [`specs/loom`](specs/loom/README.md):

```sh
rustup toolchain install nightly --profile minimal --component rust-src
bash tests/tsan-check.sh
```

Suppressions for uninstrumented C (`sqlite3.c`) and Linux `epoll` edges live in [`tests/tsan.supp`](tests/tsan.supp). Pass `TSAN_TOOLCHAIN=nightly-YYYY-MM-DD` to test a specific nightly build.

### Commit and pull request format

Commits and pull requests have the same form. `tests/change-form.py` checks it, and a commit in any other form is not merged.

```text
fix(cli): name the file that could not be read

Why: the command stopped with "not found" and did not say which file it meant.
What: the message now shows the full path.
Checked: a new test with a missing file. It failed before this change.
Not checked: nothing
```

- **Title:** `type(area): what changes`, at most 72 characters, a small letter after the colon, no full stop at the end.
- **Types:** feat, fix, perf, docs, test, build, ci, refactor, chore.
- **Areas, exactly one:** access, audit, auth, ci, cli, deploy, deps, docs, export, harnesses, import, install, mcp, redact, release, schema, server, site, specs, spool, store, tests, web.
- **Four parts, in this order, none empty:** `Why:`, `What:`, `Checked:`, `Not checked:`. Each begins a line. Lists inside a part are fine. If nothing is left to check, write `Not checked: nothing`.
- **Lines such as `Co-authored-by:` or `Fixes #12`:** at the very end of a commit, after an empty line.
- **Merges:** keep the title git gives them (`git merge --no-edit`). They need nothing else.
- **Reverts:** keep the title `Revert "..."`, and add the four parts. Put git's line `This reverts commit ...` under `What:`. A revert made by CI needs neither if it is exactly the reverse of the merge it names.

To check before you push:

```sh
python3 tests/change-form.py range origin/develop..HEAD
python3 tests/change-form.py pr --title "fix(cli): ..." --body description.md
```

### Maintainer pull requests

- Open pull requests against `develop` (never push directly to `main`).
- Keep changes focused and add regression tests for every bug fix.
- Follow the project comment policy: write zero narrative or trailing comments;
  use standalone `// why:` / `# why:` lines only for counter-intuitive
  invariants, plus mandatory safety directives (`// SAFETY:`, `# shellcheck`).
- Never use em-dashes (U+2014) in documentation, UI copy, or code.

</details>
