"""Small OTLP/HTTP client for Python applications. No prompts are captured implicitly."""

import atexit
import functools
import inspect
import json
import queue
import re
import secrets
import threading
import time
from contextlib import contextmanager
from contextvars import ContextVar
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

__all__ = ["init", "trace", "span", "current_span", "flush", "score", "Span"]

_current = ContextVar("tapekeep_span", default=None)
_client = None
_operations = {"llm": "chat", "tool": "execute_tool", "agent": "invoke_agent",
               "retrieval": "retrieval"}
_sensitive = re.compile(
    r"password|passwd|secret|api[-_. ]?key|authorization|cookie|access[-_. ]?token|"
    r"refresh[-_. ]?token|(^|[._-])token$", re.I)
_secrets = re.compile(
    r"-----BEGIN [^-\n]*PRIVATE KEY-----[\s\S]*?-----END [^-\n]*PRIVATE KEY-----|"
    r"\b(?:bearer|basic)\s+[\w./+=-]+|"
    r"\b(?:sk-[\w-]{6,}|tk_(?:rd|ing|mcp|exp|adm)_[\w-]+|gh[pousr]_[\w-]+|github_pat_[\w-]+|AKIA[A-Z0-9]{16})|"
    r"""(?:api[-_ ]?key|token|password|passwd|secret|authorization)["']?\s*[:=]\s*(?:"[^"]*"|'[^']*'|(?:(?:bearer|basic)\s+)?[^\s,;]+)""",
    re.I)
_mask = "[REDACTED]"


def _endpoint(value):
    parts = urlsplit(value)
    local = parts.hostname in ("localhost", "127.0.0.1", "::1")
    if not (parts.hostname and (parts.scheme == "https" or (local and parts.scheme == "http"))):
        raise ValueError("Use HTTPS or a loopback HTTP URL")
    if parts.username is not None or parts.query or parts.fragment:
        raise ValueError("Use a base URL without credentials, query or fragment")
    return value.rstrip("/")


class _NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


class _Client:
    def __init__(self, url, token, otlp_url, service, repo, redact):
        self.url = _endpoint(url)
        self.otlp = _endpoint(otlp_url or url)
        self.token = token
        self.hook = redact
        self.http = build_opener(ProxyHandler({}), _NoRedirect())
        self.resource = [self.attribute("service.name", service)]
        if repo:
            self.resource.append(self.attribute("vcs.repository.url.full", repo))
        self.pending = queue.Queue(maxsize=1024)
        self.failed = threading.Event()
        self.worker = threading.Thread(target=self._work, name="tapekeep", daemon=True)
        self.worker.start()

    def clean(self, text):
        if self.token:
            text = text.replace(self.token, _mask)
        text = _secrets.sub(_mask, text)
        return self.hook(text) if self.hook else text

    def attribute(self, key, value):
        if _sensitive.search(key) and key != "gen_ai.response.time_to_first_token":
            value = _mask
        if isinstance(value, bool):
            item = {"boolValue": value}
        elif isinstance(value, int):
            item = {"intValue": str(value)}
        elif isinstance(value, float):
            item = {"doubleValue": value}
        else:
            if not isinstance(value, str):
                value = json.dumps(value, ensure_ascii=False, allow_nan=False)
            item = {"stringValue": self.clean(value)}
        return {"key": self.clean(key), "value": item}

    def post(self, path, body):
        base = self.otlp if path == "/v1/traces" else self.url
        headers = {"Content-Type": "application/json", "X-Tapekeep-Protocol": "1"}
        if self.token and base == self.url:
            headers["Authorization"] = "Bearer " + self.token
        req = Request(base + path, json.dumps(body, allow_nan=False).encode(), headers)
        with self.http.open(req, timeout=5) as response:
            return json.loads(response.read() or b"{}")

    def _work(self):
        while True:
            item = self.pending.get()
            if item is None:
                return
            batch = [item]
            deadline = time.monotonic() + 0.2
            while len(batch) < 64:
                try:
                    batch.append(self.pending.get(timeout=max(0, deadline - time.monotonic())))
                except queue.Empty:
                    break
                if batch[-1] is None:
                    batch.pop()
                    break
            try:
                scope = {"scope": {"name": "tapekeep-sdk"}, "spans": batch}
                group = {"resource": {"attributes": self.resource}, "scopeSpans": [scope]}
                reply = self.post("/v1/traces", {"resourceSpans": [group]})
                if int(reply.get("partialSuccess", {}).get("rejectedSpans", 0)):
                    self.failed.set()
            except Exception:
                self.failed.set()
            finally:
                for _ in batch:
                    self.pending.task_done()

    def flush(self):
        self.pending.join()
        ok = not self.failed.is_set()
        self.failed.clear()
        return ok


def init(url="http://127.0.0.1:7620", token=None, *, otlp_url=None,
         service="python", repo=None, redact=None):
    """Configure the archive, optional separate OTLP receiver and text scrubber."""
    global _client
    new = _Client(url, token, otlp_url, service, repo, redact)
    previous, _client = _client, new
    if previous:
        previous.flush()
        previous.pending.put(None)
        previous.worker.join()


def flush():
    """Wait for queued spans. False means a span was dropped or refused."""
    return _client.flush() if _client else True


atexit.register(flush)


class Span:
    def __init__(self, name, kind, attributes):
        self.name = name
        self.client = _client
        parent = current_span()
        self.trace_id = parent.trace_id if parent else secrets.token_hex(16)
        self.parent_span_id = parent.span_id if parent else None
        self.span_id = secrets.token_hex(8)
        self.start = time.time_ns()
        self.clock = time.monotonic_ns()
        self.attributes = dict(attributes)
        self.attributes["gen_ai.operation.name"] = _operations[kind]
        if kind == "tool":
            self.attributes["gen_ai.tool.name"] = name

    def first_token(self):
        """Record time to first token once, in OTLP seconds."""
        self.attributes.setdefault("gen_ai.response.time_to_first_token",
                                   (time.monotonic_ns() - self.clock) / 1e9)

    def usage(self, *, model=None, input_tokens=None, output_tokens=None,
              cache_read_tokens=None, cost_usd=None):
        for key, value in {
            "gen_ai.request.model": model,
            "gen_ai.usage.input_tokens": input_tokens,
            "gen_ai.usage.output_tokens": output_tokens,
            "gen_ai.usage.cache_read.input_tokens": cache_read_tokens,
            "gen_ai.usage.cost_usd": cost_usd,
        }.items():
            if value is not None:
                self.attributes[key] = value

    def _finish(self, failed):
        if not self.client or self.client is not _client:
            return
        try:
            end = self.start + time.monotonic_ns() - self.clock
            item = {
                "traceId": self.trace_id, "spanId": self.span_id,
                "name": self.client.clean(self.name), "kind": 1,
                "startTimeUnixNano": str(self.start), "endTimeUnixNano": str(end),
                "status": {"code": 2 if failed else 1},
                "attributes": [self.client.attribute(k, v) for k, v in self.attributes.items()],
            }
            if self.parent_span_id:
                item["parentSpanId"] = self.parent_span_id
            self.client.pending.put_nowait(item)
        except Exception:
            # Never send unsanitized values or mask an application exception.
            self.client.failed.set()


def current_span():
    return _current.get()


@contextmanager
def span(name, *, kind="agent", model=None, attributes=None):
    """Time a unit of work and propagate its parent across async tasks."""
    active = Span(name, kind, attributes or {})
    active.usage(model=model)
    reset = _current.set(active)
    failed = True
    try:
        yield active
        failed = False
    finally:
        _current.reset(reset)
        active._finish(failed)


def trace(name=None, *, kind="agent", model=None, attributes=None):
    """Decorate a regular function or coroutine without capturing arguments."""
    def decorate(fn):
        def scope():
            return span(name or fn.__qualname__, kind=kind, model=model, attributes=attributes)

        @functools.wraps(fn)
        async def coroutine(*args, **kwargs):
            with scope():
                return await fn(*args, **kwargs)

        @functools.wraps(fn)
        def regular(*args, **kwargs):
            with scope():
                return fn(*args, **kwargs)

        return coroutine if inspect.iscoroutinefunction(fn) else regular
    return decorate


def score(session_uid, name, value=None, *, event_uid=None, label=None, comment=None):
    """Record a score against an archived session or event UID."""
    if not _client:
        raise RuntimeError("Call tapekeep_sdk.init() first")
    fields = dict(session_uid=session_uid, event_uid=event_uid, name=name,
                  value_num=value, label=label, comment=comment)
    clean = {k: _client.clean(v) if isinstance(v, str) else v for k, v in fields.items()}
    return _client.post("/v1/scores", dict(clean, source="api"))
