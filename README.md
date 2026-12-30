# <picture><source media="(prefers-color-scheme: dark)" srcset="https://tapekeep.dev/brand/mark-dark.svg"><img src="https://tapekeep.dev/brand/mark.svg" alt="" width="38" height="38" align="absmiddle"></picture> Tapekeep

Tapekeep saves your AI coding sessions in one searchable archive on your computer. Use it to find a command that failed and the edit that followed. It works with [12 coding tools](docs/guide.md#supported-coding-tools), including Claude Code, Codex and Cursor.

## Install

If asked to start Tapekeep, type **n** to try the demo first. **Enter** starts importing your sessions.

**Linux or macOS**

```sh
curl -fsSL https://get.tapekeep.dev/install.sh | sh
```

**Windows x64 in PowerShell**

```powershell
irm https://get.tapekeep.dev/install.ps1 | iex
```

<details>
<summary>npm, uv, Homebrew or Scoop</summary>

| With | Run |
|---|---|
| npm | `npm install -g @agentoss/tapekeep` |
| uv | `uv tool install tapekeep` |
| pipx | `pipx install tapekeep` |
| Homebrew | `brew install AgentOSS-org/tap/tapekeep` |
| Scoop | `scoop bucket add agentoss https://github.com/AgentOSS-org/scoop-bucket`, then `scoop install tapekeep` |

Update Tapekeep the same way you installed it. `tapekeep update` is for the install scripts above.

</details>

<details>
<summary>Requirements</summary>

The installer needs OpenSSH and, on Linux, glibc. You can also [build from source](docs/guide.md#build-from-source).

</details>

## Try the demo

The demo uses only sample sessions. Run it in a new terminal, so your shell finds `tapekeep`.

```sh
tapekeep demo
```

Use the URL and sign-in details printed in your terminal. Search for `SQLITE_BUSY`, open the session and select **Next error**.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/demo-timeline-dark.png">
  <img src="docs/demo-timeline-light.png" width="840" alt="Timeline of a 14-step sample session. Failed steps 5 and 9 are red, and step 5 is selected.">
</picture>

*Step 5 shows the database lock. Step 7 shows the edit to `cursor.rs`. All 18 tests pass at step 13.*

**Ctrl+C** discards the sample archive.

## Save your own sessions

1. [Exclude private folders](docs/guide.md#skip-folders). The first run imports sessions from every repository.

2. Check for secrets without uploading anything.

   ```sh
   tapekeep audit
   ```

3. Start the archive and open the [local console](http://127.0.0.1:7620/sessions).

   ```sh
   tapekeep up
   ```

Your prompt comes back when the import is done, and recording goes on in the background. `tapekeep down` stops it. Your archive stays on disk.

`tapekeep update` installs the newest signed version and starts the server again.

### Top gotchas

- Redaction can miss secrets. Review sessions before sharing.
- Folder exclusions leave saved sessions intact. [JSONL](docs/guide.md#import-your-own-sessions) and [OpenTelemetry](docs/guide.md#collect-opentelemetry) imports bypass them.
- Missing a session? Run `tapekeep status` and check [the 12 harnesses](docs/guide.md#supported-coding-tools).

## Team hosting and cost

Tapekeep is free. Use it locally or [host your own team server](https://tapekeep.dev/docs#vpc). [Ask us about managed hosting](https://tapekeep.dev/managed).

Use `--allow-repo` to [choose which repositories to share](docs/guide.md#choose-repositories).

---

[Search and export](docs/guide.md#search-and-export) · [Agent setup](AGENT_GUIDE.md) · [Changelog](CHANGELOG.md) · [Feedback](CONTRIBUTING.md) · [Security](SECURITY.md)

[Apache 2.0](LICENSE) · Built by [agentoss.org](https://agentoss.org)
