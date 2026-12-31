# From a trace to a regression test

Use a v2 archive and scoped tokens for the repositories you want to inspect.
With the configuration saved by `tapekeep up`, the CLI selects the read
token for queries and the ingest token for writes. For a team archive,
save both credentials with `tapekeep login` or provide them in CI.

| Operation | Accepted token scopes |
| --- | --- |
| Query SQL, inspect signals, dry-run a rule, list datasets or items, compare runs | Read, MCP read, export, admin |
| Record a score, create a dataset, promote a trace, submit a run | Ingest, admin |
| Backfill signals and costs, see who is recording | Read, MCP read, export, admin |
| Report that a collector is recording | Ingest, admin |

`--token` or `TAPEKEEP_TOKEN` overrides the saved credentials. An eval run
needs both permissions. Use `--read-token` or `TAPEKEEP_READ_TOKEN` for
the read requests made by `eval run` when supplying an ingest token for the
submission.

## SQL Lab

Run a read-only query in SQL Lab or from the terminal. Both use
`POST /v1/sql` and see only the rows available to the caller.

```sh
tapekeep sql 'SELECT repo_slug, COUNT(*) AS traces FROM v_traces GROUP BY repo_slug ORDER BY traces DESC'
tapekeep sql 'SELECT trace_uid, span_uid, model, ttft_ms FROM v_spans WHERE ttft_ms > 5000 ORDER BY ttft_ms DESC' --limit 50 --format csv > slow.csv
tapekeep sql 'SELECT name, AVG(value_num) AS mean FROM v_scores GROUP BY name' --json
```

Use one `SELECT` or `WITH` query against `v_traces`, `v_spans`, `v_scores`,
`v_signals`, `v_signal_hits`, `v_datasets` or `v_eval_runs`. The default limit
is 200 rows and the archive caps it at 1,000. The default table aligns text
for a terminal. CSV includes a header and uses empty cells for nulls.
`--format json` and `--json` include column names, rows, elapsed time, backend
and the `truncated` flag. Use the trace and span IDs as session and event
UIDs in the commands below.

## Investigate signals and add a score

```sh
tapekeep signals
tapekeep signals hits --signal retry-loop --limit 20
tapekeep signals hits --session ses_abc --json
tapekeep signals test latency-spike
tapekeep signals backfill
tapekeep score ses_abc --name correctness --value 1 --label pass
tapekeep score ses_abc --span evt_xyz --name relevance --label miss --comment 'Wrong account'
```

`signals` defaults to `list`. Built-in rules are `retry-loop`, `cache-thrash`,
`secret-in-prompt`, `scope-drift` and `latency-spike`. The `test` command
accepts a rule ID or name and scans up to 200 visible sessions without
saving hits. Scores created with the CLI use source `human`. Omit `--span`
to score the session.

### Evaluate the sessions you already have

New rules look at each session as it arrives. To evaluate older sessions,
run a backfill. It also estimates the cost of sessions whose tool reported
none.

```sh
tapekeep signals backfill
tapekeep signals backfill --rule retry-loop --limit 500 --no-costs
```

A backfill covers the newest sessions that you may see: 2,000 by default,
5,000 at most. It runs every deterministic rule that is turned on, or the
one you name. Running it again adds nothing twice, and hits that exist stay.
The archive runs one backfill at a time and answers `409` to a second one.
The same operation is `POST /v1/signals/backfill`:

```json
{ "rule_id": "retry-loop", "limit": 500, "include_costs": false }
```

The answer counts the sessions scanned, the rules evaluated, the hits added
and the traces that got an estimate, and `prices_as_of` gives the date of
the price list.

## Estimated costs

When a coding tool logs tokens but no cost, the archive estimates the cost
from the API list prices built into this version. `cost_estimated` is true
for such a cost in sessions, spans, `v_traces` and `v_spans`. A trace is
marked as soon as one of its spans is an estimate. In SQL the column holds
0 or 1 on SQLite, and a boolean on PostgreSQL.

A reported cost always replaces an estimate. The cost stays null if the
model has no known price, or if the log hides what a price depends on, such
as a special service tier. An estimate says what the same tokens cost over
the API. With a subscription you may pay something else.

## See who is recording

`tapekeep watch` tells the archive once a minute that it records, and once
more when it stops. It sends the ID of the collector, its version and the
word `active` or `stopped`. An older archive ignores this. Every upload
counts as a sign of life too.

`GET /v1/collectors/status` lists the people in your team with one state
each:

| State | Meaning |
| --- | --- |
| `recording` | A collector was heard from in the last 180 seconds |
| `stopped` | The last collector to report said that it stopped |
| `offline` | The collectors went silent without saying that they stopped |
| `never` | No collector has reported, and you can see no session of this person |

A token limited to some repositories sees only the people with sessions in
them.

## Build a dataset

```sh
tapekeep dataset create refunds --description 'Refund policy edge cases'
tapekeep dataset add refunds --from-trace ses_abc --span evt_xyz --title 'Duplicate refund'
tapekeep dataset items refunds --json
tapekeep dataset list
```

Use a dataset ID or its name. Omitting `--span` promotes the trace. The
archive supplies redacted input and expected output. When an ingest token
promotes a trace, the response hides both fields. Run `tapekeep dataset items refunds --json`
with read access to inspect the stored cases and their `expected_json`
before using the dataset as a gate. For explicit assertions, add a case
with `POST /v1/datasets/refunds/items` and the following JSON body.

```json
{
  "title": "Duplicate refund",
  "input_json": { "request_id": 42, "previously_refunded": true },
  "expected_json": { "contains": "already refunded", "exit_code": 0 },
  "metadata_json": { "team": "billing" }
}
```

## Run locally or in CI

`--cmd` is trusted shell code that runs **on the CLI machine** once per
case. Use a fixed command from your own repository. Never interpolate
untrusted case text into shell code. The subprocess receives one JSON
document on stdin, followed by a newline. The CLI removes `TAPEKEEP_TOKEN`
and `TAPEKEEP_READ_TOKEN` from the child's environment. Limit any other
credentials available to that process.

```json
{
  "item_uid": "dsi_1",
  "title": "Duplicate refund",
  "input": { "request_id": 42, "previously_refunded": true },
  "expected": { "contains": "already refunded", "exit_code": 0 },
  "metadata": { "team": "billing" }
}
```

For a first check, save the following as `evaluate.py`. Replace the refund
decision with a call to the application under test.

```python
import json
import sys

case = json.load(sys.stdin)
answer = "already refunded" if case["input"]["previously_refunded"] else "refund sent"
print(json.dumps({"output": answer, "cost_usd": 0.0}))
```

```sh
tapekeep eval run refunds --cmd 'python3 evaluate.py' --name initial --timeout-secs 60
tapekeep eval compare evr_old evr_new --json
```

The evaluator can return plain text, JSON, or an envelope such as
`{"output":{"ok":true},"passed":true,"score":0.9,"cost_usd":0.002}`.
A boolean `passed` supplies the verdict on a successful exit. Otherwise
the CLI expects exit code zero unless `expected.exit_code` specifies
another code. It also checks all supplied assertions. `contains` accepts a
substring or a list of required substrings. `equals` compares JSON values
structurally. A string expectation acts as a substring. With no assertions
or verdict the exit status decides. An omitted score becomes 1 for pass or
0 for fail. Scores do not change the pass rate.

Each case has a 60-second default timeout and a limit of 256 KiB per
output stream. Timeouts and excess output fail that case. Output and
stderr go through the CLI redactor before the results are submitted.
Keep secrets out of evaluator output, run names and comments. A dataset
with no cases returns an error. The CLI reads the dataset oldest first in
pages of 200 items. A repeated item stops the run. Submit at most 5,000
cases and 16 MiB of results in a single run. Split larger datasets before
running them.

For CI, set `TAPEKEEP_URL` and `BASELINE_RUN_UID`, then supply an ingest
token as the secret `TAPEKEEP_TOKEN` and a read token as the secret
`TAPEKEEP_READ_TOKEN`. The runner saves the run before checking the gate.

```sh
tapekeep --url "$TAPEKEEP_URL" eval run refunds \
  --cmd 'python3 evaluate.py' --name ci --model my-model \
  --git-sha "$(git rev-parse HEAD)" --baseline "$BASELINE_RUN_UID" \
  --fail-below 0.95 --json > evaluation.json
```

A pass rate below 95% exits with status 1 and `E_EVAL_THRESHOLD` on
stderr. Equality passes. Without `--fail-below`, a completed run can
contain failed cases and still exit successfully. Omit `--json` to see
pass rate differences in percentage points, p95 latency differences in
milliseconds, cost differences in USD, and improved and regressed case
counts. With `--baseline --json`, the saved detail includes a
`comparison` object.

## Instrument an application

Install the [Python SDK](../sdks/python/README.md) or
[TypeScript SDK](../sdks/typescript/README.md) from this checkout.
Both send redacted OTLP/HTTP JSON to `/v1/traces` and submit API scores
to `/v1/scores`. Tapekeep's CLI receives spans and `tapekeepd` accepts scores
with an ingest or admin token. Run the [OTLP receiver](guide.md#collect-opentelemetry)
and specify its address separately. A shared URL works if you have a proxy
that routes both paths to the appropriate services.

```sh
tapekeep watch --otlp-listen 127.0.0.1:4318
```

```python
import os
import tapekeep_sdk as tk

tk.init(url="http://127.0.0.1:7620", token=os.environ["TAPEKEEP_TOKEN"], otlp_url="http://127.0.0.1:4318", repo="github.com/acme/api")

@tk.trace(kind="agent")
def answer():
    with tk.span("generate", kind="llm", model="gpt-4o") as call:
        call.first_token()  # call on the first streamed token
        call.usage(input_tokens=30, output_tokens=7)

answer()
tk.flush()
```

```ts
import { init, trace, flush } from "@agentoss/tapekeep-sdk";

init({ url: "http://127.0.0.1:7620", token: process.env.TAPEKEEP_TOKEN, otlpUrl: "http://127.0.0.1:4318", repo: "github.com/acme/api" });

await trace("answer", async () => {
  await trace("lookup", async () => { /* query the catalog */ }, { kind: "tool" });
});
await flush();
```

When an allowlist is configured, supply a matching repository. The SDK
keeps archive credentials off a separate OTLP endpoint. Span parents
follow the current task. The receiver converts time to first token from
seconds to milliseconds and estimates cost for recognized models with
usage counts. A supplied `gen_ai.usage.cost_usd` takes precedence.
An unpriced call can have a null cost. Use an archived session UID
(`ses_...`) and optional event UID (`evt_...`) for scores. Raw OTLP IDs
are different.

Both clients batch in memory. Check the boolean returned by `flush()`
before short-lived processes exit. A false result indicates dropped or
rejected telemetry. No prompt, response or exception text is captured
automatically. Only add attributes you intend to archive. Use a redaction
hook for private data specific to your application.
