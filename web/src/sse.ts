export interface SseMessage {
  readonly event: string;
  readonly data: string;
}

export interface SseParser {
  readonly push: (chunk: string) => SseMessage[];
}

// why: a network chunk can end in the middle of a line, or between the \r and the \n of one line end
export function createSseParser(): SseParser {
  let rest = "";
  let event = "";
  let data: string[] = [];
  return {
    push(chunk: string): SseMessage[] {
      const out: SseMessage[] = [];
      const text = rest + chunk;
      const lines = text.split(/\r\n|\n|\r/);
      rest = lines.pop() ?? "";
      if (text.endsWith("\r")) {
        rest = `${lines.pop() ?? ""}\r`;
      }
      for (const line of lines) {
        if (line === "") {
          if (data.length > 0) out.push({ event: event || "message", data: data.join("\n") });
          event = "";
          data = [];
          continue;
        }
        if (line.startsWith(":")) continue;
        const colon = line.indexOf(":");
        const field = colon < 0 ? line : line.slice(0, colon);
        const raw = colon < 0 ? "" : line.slice(colon + 1);
        const value = raw.startsWith(" ") ? raw.slice(1) : raw;
        if (field === "event") event = value;
        else if (field === "data") data.push(value);
      }
      return out;
    },
  };
}

export interface TraceIngestedEvent {
  readonly session_uid: string;
  readonly title?: string;
  readonly harness?: string;
  readonly repo_slug?: string | null;
  readonly error_count?: number;
  readonly started_at?: string;
}

export interface SignalHitEvent {
  readonly hit_uid?: string;
  readonly signal_id?: string;
  readonly signal_name: string;
  readonly severity?: string;
  readonly session_uid: string;
  readonly reason?: string;
  readonly created_at?: string;
}

export interface ScoreCreatedEvent {
  readonly score_uid?: string;
  readonly session_uid: string;
  readonly event_uid?: string | null;
  readonly name?: string;
  readonly value_num?: number | null;
  readonly label?: string | null;
}

export type StreamEvent =
  | { readonly type: "trace_ingested"; readonly data: TraceIngestedEvent }
  | { readonly type: "signal_hit"; readonly data: SignalHitEvent }
  | { readonly type: "score_created"; readonly data: ScoreCreatedEvent };

function textField(obj: Readonly<Record<string, unknown>>, key: string): string | null {
  const value = obj[key];
  return typeof value === "string" && value !== "" ? value : null;
}

// why: a newer server may send events this console does not know, and one bad line must not end the live tail
export function toStreamEvent(msg: SseMessage): StreamEvent | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(msg.data);
  } catch {
    return null;
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) return null;
  const obj = parsed as Readonly<Record<string, unknown>>;
  if (textField(obj, "session_uid") === null) return null;
  if (msg.event === "trace_ingested") {
    return { type: "trace_ingested", data: parsed as TraceIngestedEvent };
  }
  if (msg.event === "signal_hit") {
    if (textField(obj, "signal_name") === null) return null;
    return { type: "signal_hit", data: parsed as SignalHitEvent };
  }
  if (msg.event === "score_created") {
    return { type: "score_created", data: parsed as ScoreCreatedEvent };
  }
  return null;
}

// why: an older tapekeepd answers 404 here, and a proxy that buffers answers with something that is not a stream
export function streamUnsupported(status: number, contentType: string | null): boolean {
  if (status === 404 || status === 405 || status === 501) return true;
  if (status < 200 || status >= 300) return false;
  return !(contentType ?? "").toLowerCase().includes("text/event-stream");
}

export const STREAM_FIRST_RETRY_MS = 1000;
export const STREAM_MAX_RETRY_MS = 30000;

export function streamRetryDelayMs(attempt: number): number {
  const step = Math.max(0, Math.min(attempt - 1, 10));
  return Math.min(STREAM_MAX_RETRY_MS, STREAM_FIRST_RETRY_MS * 2 ** step);
}
