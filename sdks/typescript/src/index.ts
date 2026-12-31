import { AsyncLocalStorage } from "node:async_hooks";
import { randomBytes } from "node:crypto";

export interface Options {
  url?: string;
  token?: string;
  otlpUrl?: string;
  service?: string;
  repo?: string;
  redact?: (text: string) => string;
}

const operations = {
  agent: "invoke_agent",
  tool: "execute_tool",
  llm: "chat",
  retrieval: "retrieval",
};
export interface SpanOptions {
  kind?: keyof typeof operations;
  model?: string;
  attributes?: Record<string, unknown>;
}
export interface Usage {
  model?: string;
  inputTokens?: number;
  outputTokens?: number;
  cacheReadTokens?: number;
  costUsd?: number;
}

const context = new AsyncLocalStorage<Span>();
let client: Client | undefined;
const mask = "[REDACTED]";
const sensitive = /password|passwd|secret|api[-_. ]?key|authorization|cookie|access[-_. ]?token|refresh[-_. ]?token|(^|[._-])token$/i;
const secret = /-----BEGIN [^-\n]*PRIVATE KEY-----[\s\S]*?-----END [^-\n]*PRIVATE KEY-----|\b(?:bearer|basic)\s+[\w./+=-]+|\b(?:sk-[\w-]{6,}|tk_(?:rd|ing|mcp|exp|adm)_[\w-]+|gh[pousr]_[\w-]+|github_pat_[\w-]+|AKIA[A-Z0-9]{16})|(?:api[-_ ]?key|token|password|passwd|secret|authorization)["']?\s*[:=]\s*(?:"[^"]*"|'[^']*'|(?:(?:bearer|basic)\s+)?[^\s,;]+)/gi;

function endpoint(base: string): string {
  const u = new URL(base);
  const local = ["localhost", "127.0.0.1", "[::1]"].includes(u.hostname);
  if (u.protocol !== "https:" && !(u.protocol === "http:" && local)) {
    throw new Error("Use HTTPS or a loopback HTTP URL");
  }
  if (u.username || u.password || u.search || u.hash) {
    throw new Error("Use a base URL without credentials, query or fragment");
  }
  return u.toString().replace(/\/+$/, "");
}

class Client {
  readonly url: string;
  readonly otlp: string;
  readonly resource: object;
  private pending: object[] = [];
  private timer?: NodeJS.Timeout;
  private sending?: Promise<void>;
  failed = false;

  constructor(private readonly options: Options) {
    this.url = endpoint(options.url ?? "http://127.0.0.1:7620");
    this.otlp = options.otlpUrl ? endpoint(options.otlpUrl) : this.url;
    const attributes = [this.attribute("service.name", options.service ?? "node")];
    if (options.repo) attributes.push(this.attribute("vcs.repository.url.full", options.repo));
    this.resource = { attributes };
  }

  clean(value: string): string {
    const { token, redact } = this.options;
    const text = (token ? value.replaceAll(token, mask) : value).replace(secret, mask);
    return redact ? redact(text) : text;
  }

  attribute(key: string, item: unknown) {
    if (sensitive.test(key) && key !== "gen_ai.response.time_to_first_token") item = mask;
    let value;
    if (typeof item === "number") {
      if (!Number.isFinite(item)) throw new TypeError("Non-finite attribute");
      value = Number.isSafeInteger(item) ? { intValue: String(item) } : { doubleValue: item };
    } else if (typeof item === "boolean") {
      value = { boolValue: item };
    } else {
      value = { stringValue: this.clean(typeof item === "string" ? item : JSON.stringify(item)) };
    }
    return { key: this.clean(key), value };
  }

  async post(path: string, payload: unknown) {
    const base = path === "/v1/traces" ? this.otlp : this.url;
    const headers: Record<string, string> = {
      "Content-Type": "application/json",
      "X-Tapekeep-Protocol": "1",
    };
    if (this.options.token && base === this.url) headers.Authorization = "Bearer " + this.options.token;
    const response = await fetch(base + path, {
      method: "POST", headers, body: JSON.stringify(payload),
      redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Tapekeep HTTP " + response.status);
    const body = await response.text();
    return body ? JSON.parse(body) : {};
  }

  enqueue(item: object) {
    if (this.pending.length >= 1024) {
      this.failed = true;
      return;
    }
    this.pending.push(item);
    if (this.pending.length >= 64) void this.drain();
    else if (!this.timer) this.timer = setTimeout(() => void this.drain(), 200);
  }

  private async send() {
    while (this.pending.length) {
      const scopeSpans = [{ scope: { name: "@agentoss/tapekeep-sdk" }, spans: this.pending.splice(0, 64) }];
      try {
        const reply = await this.post("/v1/traces", { resourceSpans: [{ resource: this.resource, scopeSpans }] });
        if (Number(reply.partialSuccess?.rejectedSpans) > 0) this.failed = true;
      } catch {
        this.failed = true;
      }
    }
  }

  async drain() {
    clearTimeout(this.timer);
    this.timer = undefined;
    while (this.sending || this.pending.length) {
      this.sending ??= this.send().finally(() => { this.sending = undefined; });
      await this.sending;
    }
  }
}

export function init(options: Options = {}): void {
  const previous = client;
  client = new Client({ ...options });
  if (previous) void previous.drain();
}

/** Wait for the current batch. False means spans were dropped or rejected. */
export async function flush(): Promise<boolean> {
  const current = client;
  if (!current) return true;
  await current.drain();
  const ok = !current.failed;
  current.failed = false;
  return ok;
}

export function currentSpan(): Span | undefined {
  return context.getStore();
}

export class Span {
  readonly traceId: string;
  readonly spanId = randomBytes(8).toString("hex");
  readonly parentSpanId?: string;
  readonly attributes: Record<string, unknown>;
  private readonly start = BigInt(Date.now()) * 1_000_000n;
  private readonly clock = process.hrtime.bigint();
  private readonly destination = client;
  private ended = false;

  constructor(readonly name: string, options: SpanOptions = {}) {
    const parent = currentSpan();
    this.traceId = parent?.traceId ?? randomBytes(16).toString("hex");
    this.parentSpanId = parent?.spanId;
    const kind = options.kind ?? "agent";
    this.attributes = { ...options.attributes, "gen_ai.operation.name": operations[kind] };
    if (kind === "tool") this.attributes["gen_ai.tool.name"] = name;
    this.usage({ model: options.model });
  }

  firstToken() {
    this.attributes["gen_ai.response.time_to_first_token"] ??=
      Number(process.hrtime.bigint() - this.clock) / 1e9;
  }

  usage(values: Usage) {
    const data = {
      "gen_ai.request.model": values.model,
      "gen_ai.usage.input_tokens": values.inputTokens,
      "gen_ai.usage.output_tokens": values.outputTokens,
      "gen_ai.usage.cache_read.input_tokens": values.cacheReadTokens,
      "gen_ai.usage.cost_usd": values.costUsd,
    };
    for (const [key, value] of Object.entries(data)) {
      if (value !== undefined) this.attributes[key] = value;
    }
  }

  end(failed = false) {
    const dest = this.destination;
    if (!dest || this.ended) return;
    this.ended = true;
    try {
      const end = this.start + process.hrtime.bigint() - this.clock;
      dest.enqueue({
        traceId: this.traceId, spanId: this.spanId, parentSpanId: this.parentSpanId,
        name: dest.clean(this.name), kind: 1, startTimeUnixNano: String(this.start),
        endTimeUnixNano: String(end), status: { code: failed ? 2 : 1 },
        attributes: Object.entries(this.attributes).map(([k, v]) => dest.attribute(k, v)),
      });
    } catch {
      dest.failed = true;
    }
  }
}

/** Instrument sync or async work. Arguments, return values and errors stay private. */
export function trace<T>(name: string, fn: (span: Span) => T, options: SpanOptions = {}): T {
  const span = new Span(name, options);
  return context.run(span, () => {
    try {
      const result = fn(span);
      if (result && typeof (result as {then?: unknown}).then === "function") {
        void Promise.resolve(result).then(() => span.end(), () => span.end(true));
      } else {
        span.end();
      }
      return result;
    } catch (error) {
      span.end(true);
      throw error;
    }
  });
}

interface ResponseUsage {
  model?: string;
  usage?: {
    input_tokens?: number;
    prompt_tokens?: number;
    output_tokens?: number;
    completion_tokens?: number;
    prompt_tokens_details?: { cached_tokens?: number };
    input_tokens_details?: { cached_tokens?: number };
  };
}

/** Wrap an OpenAI-compatible client without importing or mutating it. */
export function observeOpenAI<T extends object>(openai: T): T {
  function wrap(target: object, path: string): object {
    return new Proxy(target, {
      get(object, key) {
        const value = Reflect.get(object, key, object);
        const name = path + String(key);
        if (["chat", "chat.completions", "responses"].includes(name) && value) {
          return wrap(value, name + ".");
        }
        if (typeof value !== "function") return value;
        if (name !== "chat.completions.create" && name !== "responses.create") return value.bind(object);
        return (...args: unknown[]) => trace("openai." + name, span => {
          const result = Reflect.apply(value, object, args) as Promise<ResponseUsage>;
          void Promise.resolve(result).then((response: ResponseUsage) => {
            const used = response?.usage;
            span.usage({
              model: response?.model,
              inputTokens: used?.input_tokens ?? used?.prompt_tokens,
              outputTokens: used?.output_tokens ?? used?.completion_tokens,
              cacheReadTokens: used?.input_tokens_details?.cached_tokens ?? used?.prompt_tokens_details?.cached_tokens,
            });
          }).catch(() => {});
          return result;
        }, { kind: "llm", model: (args[0] as {model?: string} | undefined)?.model });
      },
    });
  }
  return wrap(openai, "") as T;
}

export interface Score {
  sessionUid: string;
  name: string;
  value?: number;
  eventUid?: string;
  label?: string;
  comment?: string;
}

export async function score(input: Score): Promise<Record<string, unknown>> {
  const dest = client;
  if (!dest) throw new Error("Call init() first");
  if (input.value != null && !Number.isFinite(input.value)) throw new TypeError("Invalid score");
  const clean = (s?: string) => s == null ? null : dest.clean(s);
  return dest.post("/v1/scores", {
    session_uid: clean(input.sessionUid), event_uid: clean(input.eventUid),
    name: clean(input.name), value_num: input.value ?? null,
    label: clean(input.label), comment: clean(input.comment), source: "api",
  });
}
