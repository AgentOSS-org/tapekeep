import type { StoredEvent } from "./api";

export type SpanKind = "trace" | "agent" | "llm" | "tool" | "retrieval" | "error";
export type SpanTone = "trace" | "agent" | "llm" | "tool" | "err" | "user" | "asst" | "meta";
export type BarTone = SpanTone | "ok";

export interface ComputedSpan {
  readonly event: StoredEvent;
  readonly index: number;
  readonly depth: number;
  readonly hasChildren: boolean;
  readonly offsetMs: number;
  readonly durationMs: number;
  readonly startUnit: number;
  readonly widthUnit: number;
  readonly ttftUnit: number | null;
  readonly kindLabel: string;
  readonly kindTone: SpanTone;
  readonly barTone: BarTone;
  readonly summary: string;
}

export interface Waterfall {
  readonly spans: ReadonlyArray<ComputedSpan>;
  readonly totalMs: number;
  readonly nested: boolean;
}

// why: the indent is drawn with a fixed set of classes, and a mistaken chain must not push the text out of view
export const MAX_SPAN_DEPTH = 8;
const MAX_CLIMB = 64;

const KIND_ALIASES: Readonly<Record<string, SpanKind>> = {
  trace: "trace",
  agent: "agent",
  invoke_agent: "agent",
  create_agent: "agent",
  llm: "llm",
  chat: "llm",
  generation: "llm",
  text_completion: "llm",
  generate_content: "llm",
  tool: "tool",
  execute_tool: "tool",
  retrieval: "retrieval",
  error: "error",
};

export function spanKindOf(ev: StoredEvent): SpanKind | null {
  const raw = (ev.span_kind ?? "").trim().toLowerCase();
  return KIND_ALIASES[raw] ?? null;
}

function wholeMs(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null;
}

function rawDurationMs(rawJson: string | null): number | null {
  if (!rawJson) return null;
  try {
    return wholeMs((JSON.parse(rawJson) as { readonly duration_ms?: unknown }).duration_ms);
  } catch {
    return null;
  }
}

export function isEmptyRecord(ev: StoredEvent): boolean {
  return (
    ev.event_kind === "meta" &&
    !ev.text_body.trim() &&
    !ev.tool_name &&
    !ev.error_summary &&
    spanKindOf(ev) === null
  );
}

interface Timed {
  readonly kind: SpanKind | null;
  readonly off: number;
  readonly spanMs: number | null;
}

// why: chat readers store "the entry before this one" as the parent, which is a chain and not a span tree
function nests(parent: Timed, child: Timed): boolean {
  if (parent.kind === "trace" || parent.kind === "agent") return true;
  if (parent.kind === null || parent.spanMs === null) return false;
  return child.off >= parent.off && child.off < parent.off + Math.max(parent.spanMs, 1);
}

function parentsThatHold(
  events: ReadonlyArray<StoredEvent>,
  timed: ReadonlyArray<Timed>,
): { readonly parentOf: Int32Array; readonly depthOf: Int32Array } {
  const n = events.length;
  const at = new Map<string, number>();
  events.forEach((ev, i) => at.set(ev.event_uid, i));
  const named = new Int32Array(n).fill(-1);
  events.forEach((ev, i) => {
    const p = ev.parent_event_uid ? at.get(ev.parent_event_uid) : undefined;
    if (p !== undefined && p !== i) named[i] = p;
  });

  const parentOf = new Int32Array(n).fill(-1);
  const depthOf = new Int32Array(n);
  const state = new Uint8Array(n);
  const settle = (cur: number) => {
    const child = timed[cur]!;
    let holder = named[cur]!;
    let climbed = 0;
    while (holder !== -1 && !nests(timed[holder]!, child) && climbed < MAX_CLIMB) {
      holder = parentOf[holder]!;
      climbed += 1;
    }
    if (climbed >= MAX_CLIMB) holder = -1;
    parentOf[cur] = holder;
    depthOf[cur] = holder === -1 ? 0 : depthOf[holder]! + 1;
    state[cur] = 2;
  };

  for (let i = 0; i < n; i += 1) {
    if (state[i] !== 0) continue;
    // why: a stack of our own, because a chat of 50,000 entries is a chain that deep
    const stack = [i];
    while (stack.length > 0) {
      const cur = stack[stack.length - 1]!;
      if (state[cur] === 2) {
        stack.pop();
        continue;
      }
      state[cur] = 1;
      const p = named[cur]!;
      if (p !== -1 && state[p] === 0) {
        stack.push(p);
        continue;
      }
      // why: two entries that name each other as parent would never end
      if (p !== -1 && state[p] === 1) named[cur] = -1;
      settle(cur);
      stack.pop();
    }
  }
  return { parentOf, depthOf };
}

function label(ev: StoredEvent, kind: SpanKind | null): Pick<ComputedSpan, "kindLabel" | "kindTone" | "barTone"> {
  const isErr = ev.tool_status === "error" || Boolean(ev.error_summary) || kind === "error";
  if (isErr) {
    return { kindLabel: ev.tool_name ? `ERR ${ev.tool_name}` : "ERROR", kindTone: "err", barTone: "err" };
  }
  if (kind === "trace") return { kindLabel: "TRACE", kindTone: "trace", barTone: "trace" };
  if (kind === "agent") return { kindLabel: "AGENT", kindTone: "agent", barTone: "agent" };
  if (kind === "llm") return { kindLabel: "LLM", kindTone: "llm", barTone: "llm" };
  if (kind === "retrieval") return { kindLabel: "RETR", kindTone: "tool", barTone: "tool" };
  const isTool =
    kind === "tool" || Boolean(ev.tool_name) || ev.role === "tool" || ev.event_kind.includes("tool");
  if (isTool) {
    return {
      kindLabel: ev.tool_name ? `TOOL ${ev.tool_name}` : "TOOL",
      kindTone: "tool",
      barTone: ev.tool_status === "ok" && ev.tool_name === "bash" ? "ok" : "tool",
    };
  }
  if (!isEmptyRecord(ev) && (ev.role === "user" || ev.event_kind === "user_msg")) {
    return { kindLabel: "USER", kindTone: "user", barTone: "user" };
  }
  if (ev.event_kind === "meta") return { kindLabel: "META", kindTone: "meta", barTone: "meta" };
  return { kindLabel: ev.event_kind === "thinking" ? "THINK" : "ASST", kindTone: "asst", barTone: "asst" };
}

function firstLine(ev: StoredEvent, kind: SpanKind | null): string {
  const nothingSaid = isEmptyRecord(ev) ? (ev.role ?? "empty record") : ev.event_kind;
  const said = (ev.error_summary || ev.text_body.trim() || nothingSaid).replace(/\s+/g, " ").trim();
  return kind === "llm" && ev.model && !ev.error_summary ? `${ev.model} · ${said}` : said;
}

export function buildWaterfallSpans(events: ReadonlyArray<StoredEvent>): Waterfall {
  const n = events.length;
  if (n === 0) return { spans: [], totalMs: 0, nested: false };

  const stamps = events.map((ev) => Date.parse(ev.occurred_at));
  let first = Number.POSITIVE_INFINITY;
  for (const t of stamps) if (!Number.isNaN(t) && t < first) first = t;
  if (first === Number.POSITIVE_INFINITY) first = 0;
  const rawOffsets = stamps.map((t, i) => (Number.isNaN(t) ? i * 1000 : t - first));
  let lastOffset = 0;
  for (const off of rawOffsets) if (off > lastOffset) lastOffset = off;
  const bySequence = lastOffset <= 0 && n > 1;
  const offsets = bySequence ? events.map((_, i) => i * 1000) : rawOffsets;

  const timed: Timed[] = events.map((ev, i) => ({
    kind: spanKindOf(ev),
    off: offsets[i] ?? 0,
    spanMs: wholeMs(ev.duration_ms),
  }));
  const { parentOf, depthOf } = parentsThatHold(events, timed);

  const durations = events.map((ev, i) => {
    const measured = timed[i]!.spanMs;
    if (measured !== null) return Math.max(1, measured);
    const fromRaw = rawDurationMs(ev.raw_verbatim_json);
    if (fromRaw !== null) return Math.max(10, fromRaw);
    const next = offsets[i + 1];
    const cur = offsets[i] ?? 0;
    return next !== undefined && next > cur ? Math.max(20, Math.min(next - cur, 60000)) : 400;
  });

  const roots: number[] = [];
  const childrenOf = new Map<number, number[]>();
  for (let i = 0; i < n; i += 1) {
    const p = parentOf[i]!;
    if (p === -1) {
      roots.push(i);
      continue;
    }
    const list = childrenOf.get(p);
    if (list) list.push(i);
    else childrenOf.set(p, [i]);
  }
  for (const list of childrenOf.values()) {
    list.sort((a, b) => (offsets[a] ?? 0) - (offsets[b] ?? 0) || a - b);
  }

  const order: number[] = [];
  const todo = [...roots].reverse();
  while (todo.length > 0) {
    const cur = todo.pop()!;
    order.push(cur);
    const kids = childrenOf.get(cur);
    if (kids) for (let k = kids.length - 1; k >= 0; k -= 1) todo.push(kids[k]!);
  }

  // why: a trace or agent span that has no length of its own lasts as long as what runs inside it
  for (let k = order.length - 1; k >= 0; k -= 1) {
    const cur = order[k]!;
    const kids = childrenOf.get(cur);
    if (!kids || timed[cur]!.spanMs !== null) continue;
    let end = 0;
    for (const kid of kids) end = Math.max(end, (offsets[kid] ?? 0) + (durations[kid] ?? 0));
    const inside = end - (offsets[cur] ?? 0);
    if (inside > 0) durations[cur] = inside;
  }

  let totalMs = 0;
  for (let i = 0; i < n; i += 1) {
    totalMs = Math.max(totalMs, (offsets[i] ?? 0) + (durations[i] ?? 0));
  }
  const safeTotal = Math.max(totalMs, 100);

  const spans = order.map((at, index): ComputedSpan => {
    const ev = events[at]!;
    const kind = timed[at]!.kind;
    const off = Math.max(0, offsets[at] ?? 0);
    const dur = durations[at] ?? 0;
    const startUnit = Math.max(0, Math.min(992, (off / safeTotal) * 1000));
    const widthUnit = Math.max(6, Math.min(1000 - startUnit, (dur / safeTotal) * 1000));
    const ttft = wholeMs(ev.ttft_ms);
    return {
      event: ev,
      index,
      depth: depthOf[at]!,
      hasChildren: childrenOf.has(at),
      offsetMs: off,
      durationMs: dur,
      startUnit,
      widthUnit,
      ttftUnit:
        ttft !== null && ttft > 0 && dur > 0
          ? startUnit + Math.min(0.98, ttft / dur) * widthUnit
          : null,
      ...label(ev, kind),
      summary: firstLine(ev, kind),
    };
  });

  return { spans, totalMs, nested: childrenOf.size > 0 };
}

export interface FoldedSpans {
  readonly rows: ReadonlyArray<ComputedSpan>;
  readonly hidden: ReadonlyMap<string, number>;
}

// why: the rows come parent first, so everything deeper that follows a folded row is inside it
export function foldSpans(
  spans: ReadonlyArray<ComputedSpan>,
  folded: ReadonlySet<string>,
): FoldedSpans {
  if (folded.size === 0) return { rows: spans, hidden: new Map() };
  const rows: ComputedSpan[] = [];
  const hidden = new Map<string, number>();
  let under: ComputedSpan | null = null;
  for (const span of spans) {
    if (under && span.depth > under.depth) {
      hidden.set(under.event.event_uid, (hidden.get(under.event.event_uid) ?? 0) + 1);
      continue;
    }
    under = span.hasChildren && folded.has(span.event.event_uid) ? span : null;
    rows.push(span);
  }
  return { rows, hidden };
}
