# <picture><source media="(prefers-color-scheme: dark)" srcset="https://tapekeep.dev/brand/mark-dark.svg"><img src="https://tapekeep.dev/brand/mark.svg" alt="" width="38" height="38" align="absmiddle"></picture> Tapekeep

Find a failed command and the edit that fixed it. Tapekeep saves your sessions from Claude Code, Codex, Cursor and [other coding tools](docs/guide.md#supported-coding-tools) in one searchable local archive.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/demo-timeline-dark.png">
  <img src="docs/demo-timeline-light.png" width="840" alt="Sample session timeline with two failed commands, at steps 5 and 9. Step 5 is selected.">
</picture>

**Sample data** · The red bars mark failures at steps 5 and 9. At step 13, all 18 tests pass.

## Try the demo

<details>
<summary>Install on Linux, macOS or Windows</summary>

If prompted to start Tapekeep, choose **n** to try the demo first.

**Linux or macOS**

```sh
curl -fsSL https://get.tapekeep.dev/install.sh | sh
```

**Windows x64 · PowerShell**

```powershell
irm https://get.tapekeep.dev/install.ps1 | iex
```

As an alternative, [build from source](docs/guide.md#build-from-source).

</details>

Start a temporary archive with sample sessions.

```sh
tapekeep demo
```

Use the URL and sign-in details from your terminal. Search for `SQLITE_BUSY`, open the session and select **Next error**. Step **5** shows the database lock. Step **7** shows the edit to `cursor.rs`.

Press **Ctrl+C** to discard the demo.

## Archive your sessions

**Keep 1.0.0 local.** `tapekeep connect` and `tapekeep login` can send earlier chats and sessions from other repositories to your team. Some [API keys and sign-in codes](CHANGELOG.md#known-issues) can remain readable.

On first use, `up` imports existing sessions across repositories. [Exclude sensitive folders](docs/guide.md#excluding-sessions) first. Check for secrets and expiring chats locally with `tapekeep audit`.

```sh
tapekeep up
```

Open the [local console](http://127.0.0.1:7620/sessions). **Ctrl+C** stops collection and keeps the archive.

## Top gotchas

- [Folder exclusions](docs/guide.md#skip-folders) leave saved sessions in place. [JSONL imports](docs/guide.md#import-your-own-sessions) and [OpenTelemetry](docs/guide.md#collect-opentelemetry) bypass them.
- Missing a session? Run `tapekeep status` and [check support for all 12 harnesses](docs/guide.md#supported-coding-tools).

### Cost

Local use is free. You pay for hosting, storage and backups on a team server.

[Search and export](docs/guide.md#search-and-export) · [MCP setup](AGENT_GUIDE.md) · [Feedback](CONTRIBUTING.md) · [Security](SECURITY.md)

[Apache 2.0](LICENSE) · Built by [agentoss.org](https://agentoss.org)
