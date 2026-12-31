# tapekeep-sdk for Python

Python 3.9+ with no runtime dependencies. Apache-2.0.

From the repository root, run `python3 -m pip install ./sdks/python`.

```python
import os
import tapekeep_sdk as tk

tk.init(url="http://127.0.0.1:7620", token=os.environ["TAPEKEEP_TOKEN"], otlp_url="http://127.0.0.1:4318", repo="github.com/acme/api")

@tk.trace(kind="agent")
def answer():
    with tk.span("lookup", kind="tool"):
        pass  # Query your catalog.
    with tk.span("generate", kind="llm", model="gpt-4o") as generation:
        generation.first_token()  # Call when the first token arrives.
        generation.usage(input_tokens=120, output_tokens=40, cache_read_tokens=20)

answer()
if not tk.flush():
    print("Some spans were dropped or rejected")
```

Start the loopback receiver with `tapekeep watch --otlp-listen 127.0.0.1:4318`.
Use the repository slug allowed by your collector. Set `TAPEKEEP_TOKEN`
to an ingest or admin token to record scores. The CLI receives spans and
`tapekeepd` accepts scores. With a proxy serving both routes on one base,
you can omit the separate OTLP URL.

```python
tk.init(url=os.environ["TAPEKEEP_URL"], token=os.environ["TAPEKEEP_TOKEN"])
```

Spans go to `POST /v1/traces` and scores to `POST /v1/scores`. The archive
token is sent only to the archive base. Use HTTPS off loopback. Use the
archive session and event UIDs for feedback.

```python
record = tk.score("ses_abc", "quality", 0.9, event_uid="evt_123", label="pass")
```

- Use `@tk.trace("name", kind="llm")` with regular or async functions.
  Inside, `tk.current_span()` gives access to the same usage and timing
  helpers. The context follows nested calls and asynchronous tasks.
- Kinds are `agent`, `llm`, `tool` and `retrieval`. Pass
  `cost_usd=0.002` to `usage()` to supply an explicit cost. Otherwise
  the receiver can estimate known models from token counts.
- Function arguments, return values and exception messages stay private.
  Pass an `attributes` dictionary for additional telemetry. Common secret
  keys, API tokens and authorization values are masked before enqueueing.
  For application-specific text add a hook such as
  `redact=lambda text: text.replace("customer-name", "[customer]")`
  to `init()`. The hook also sees attribute keys. Avoid sending sensitive
  data in names or attributes. A hook error drops the span.
- The in-memory queue holds 1,024 spans. A daemon thread sends batches of
  up to 64 after at most 200 ms of collection. Call `flush()` for short
  jobs. It waits for queued sends and returns false on drops or errors.
  `score()` sends synchronously and returns the archive response.
- Run `python3 -B -m unittest` in this directory to test against a local
  stub on a temporary port.
