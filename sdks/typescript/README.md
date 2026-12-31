# @agentoss/tapekeep-sdk

Node.js 20+ with native fetch and no runtime dependencies. Apache-2.0.
From this directory, run `npm ci` and `npm pack`, then install the resulting
tarball in your application with `npm install /path/to/archive.tgz`.

```ts
import { init, trace, flush, score } from "@agentoss/tapekeep-sdk";

init({ url: "http://127.0.0.1:7620", token: process.env.TAPEKEEP_TOKEN, otlpUrl: "http://127.0.0.1:4318", repo: "github.com/acme/api" });

await trace("answer", async () => {
  await trace("lookup", async () => { /* query your catalog */ }, { kind: "tool" });
  await trace("generate", async call => {
    call.firstToken(); // Call when the first streamed token arrives.
    call.usage({ inputTokens: 120, outputTokens: 40, cacheReadTokens: 20 });
  }, { kind: "llm", model: "gpt-4o" });
});
if (!await flush()) console.warn("Some spans were dropped or rejected");
```

Start the loopback receiver with `tapekeep watch --otlp-listen 127.0.0.1:4318`.
Supply a repository slug that your collector allows. Set `TAPEKEEP_TOKEN`
to an ingest or admin token to record scores. The CLI receives spans and
`tapekeepd` accepts scores. If a proxy serves both `POST /v1/traces` and
`POST /v1/scores` from one base, use
`init({ url: process.env.TAPEKEEP_URL, token: process.env.TAPEKEEP_TOKEN })`.
The archive token stays off a separate OTLP endpoint. Use HTTPS off loopback.

`trace(name, fn, options)` preserves sync and async return types and
tracks parent spans across promises via AsyncLocalStorage. Use
`currentSpan()` within a callback to access its span. Kinds are `agent`,
`llm`, `tool` and `retrieval`. Pass `costUsd` to `usage()` for an explicit
cost. The receiver can estimate cost from token counts for known models.

To capture response model and token counts from a compatible OpenAI
client you already use, wrap the instance once.

```ts
import { observeOpenAI } from "@agentoss/tapekeep-sdk";

const client = observeOpenAI(openai);
const response = await client.responses.create({ model: "gpt-4o", input: "Hello" });
```

The wrapper covers `responses.create` and `chat.completions.create`. It
records usage present on the resolved response. To time stream consumption,
wrap your own iteration with `trace` and call `firstToken()` on the first
chunk. The wrapper does not read the stream.

Submit feedback using the session and optional event UIDs from the archive.

```ts
await score({ sessionUid: "ses_abc", eventUid: "evt_123", name: "quality", value: 0.9, label: "pass" });
```

Function arguments, responses and exception messages stay private.
Use the `attributes` option for additional telemetry. The client masks
common secret keys, API tokens and authorization values before enqueueing.
Add a text hook to `init` for your own data, for example
`redact: text => text.replaceAll("customer-name", "[customer]")`.
The hook also sees attribute keys. A hook error drops the span.
Avoid putting sensitive text into telemetry.

The in-memory queue holds 1,024 spans and drains in batches of up to 64.
A 200 ms timer starts the send for smaller batches. Await `flush()`
before a job exits. It returns false for dropped or rejected spans.

Run `npm test` for a strict TypeScript build and the local HTTP tests.
