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

### Commit sign-off

Sign off every commit to certify the [Developer Certificate of Origin 1.1](https://developercertificate.org/).
Each sign-off confirms you have the right to submit that change under the project license.
A sign-off cannot replace the CLA.

```sh
git commit -s
```

That adds a line using the name and email in your git config:

```text
Signed-off-by: Your Name <you@example.com>
```

The email must match the commit's author email, and the sign-off is public and permanent. A GitHub `noreply` address is fine. To fix commits you already made, run `git rebase --signoff origin/<base branch>` and push again.

If you write software for a living, check that your employer allows you to contribute.

You may use AI tools, but only a person can sign off. Do not list an AI tool as an author, co-author or signer.

### Local development

1. Install the pinned Rust toolchain (`rust-toolchain.toml`) and the Node.js version in [`.node-version`](.node-version).
2. Enable the repository commit-message hook. It refuses a message that is not in
   the form below, and shows why. It needs Python 3.8 or newer:
   ```sh
   git config core.hooksPath .githooks
   ```
   Only people may appear in commit `Author`
   or `Co-authored-by:` trailers (never list AI models as commit authors or
   co-authors).
3. Run the local checks before pushing:
   ```sh
   cargo fetch --locked
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --locked --offline -- -D warnings
   cargo test --workspace --locked --offline
   ./tests/gates.sh
   ```

### Commit and pull request format

Commits and pull requests have the same form. `tests/change-form.py` checks it, and a commit in any other form is not merged.

```text
fix(cli): name the file that could not be read

Why: the command stopped with "not found" and did not say which file it meant.
What: the message now shows the full path.
Checked: a new test with a missing file. It failed before this change.
Not checked: nothing

Signed-off-by: Your Name <you@example.com>
```

- **Title:** `type(area): what changes`, at most 72 characters, a small letter after the colon, no full stop at the end.
- **Types:** feat, fix, perf, docs, test, build, ci, refactor, chore.
- **Areas, exactly one:** access, audit, auth, ci, cli, deploy, deps, docs, export, harnesses, import, install, mcp, redact, release, schema, server, site, specs, spool, store, tests, web.
- **Four parts, in this order, none empty:** `Why:`, `What:`, `Checked:`, `Not checked:`. Each begins a line. Lists inside a part are fine. If nothing is left to check, write `Not checked: nothing`.
- **At the end of a commit:** an empty line, then `Signed-off-by:` (`git commit -s` adds it). A pull request does not need it.
- **Merges:** keep the title git gives them (`git merge --no-edit`). They need nothing else.
- **Reverts:** keep the title `Revert "..."`, and add the four parts. Put git's line `This reverts commit ...` under `What:`. A revert made by CI needs neither if it is exactly the reverse of the merge it names.

To check before you push:

```sh
python3 tests/change-form.py range origin/main..HEAD
python3 tests/change-form.py pr --title "fix(cli): ..." --body description.md
```

### Maintainer pull requests

- Open pull requests against `main` (never push directly to it).
- Keep changes focused and add regression tests for every bug fix.
- Follow the project comment policy: write zero narrative or trailing comments;
  use standalone `// why:` / `# why:` lines only for counter-intuitive
  invariants, plus mandatory safety directives (`// SAFETY:`, `# shellcheck`).
- Never use em-dashes (U+2014) in documentation, UI copy, or code.

</details>
