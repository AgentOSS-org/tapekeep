import { outputBlocks, jsonPieces } from "./outputChunks";
import {
  type FormEvent,
  type MouseEvent as ReactMouseEvent,
  type ReactNode,
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import {
  type AdminOverview,
  type ArchiveStats,
  type FailureAggregate,
  type KindCounts,
  type ListedSession,
  type LiveTailStatus,
  type MintedTokenResponse,
  type PrincipalInfo,
  type ScoreRecord,
  type SessionCounts,
  type SessionDetail,
  type SessionFamily,
  type SessionKind,
  type SessionSummary,
  type SignalHit,
  type SignalRule,
  type StoredEvent,
  deleteScore,
  fetchAdminOverview,
  fetchDatasets,
  fetchExport,
  fetchFailures,
  fetchFamily,
  fetchMe,
  fetchSessionCounts,
  fetchSessionDetail,
  fetchSessionScores,
  fetchSessions,
  fetchSignalHits,
  fetchSignals,
  fetchStats,
  isAbort,
  isUnreachable,
  isUnsupported,
  loginWithPassword,
  logoutSession,
  mintAdminToken,
  openLiveTail,
  revokeAdminToken,
  setSignInExpiredHandler,
} from "./api";
import { ColHelp } from "./ColHelp";
import { Cost } from "./Cost";
import { useCollectors } from "./collectors";
import { EvalsView } from "./EvalsView";
import { formatDurationMs, formatRelativeAge, formatScore, isNumber, scoreTone, shortUid } from "./format";
import { FindingRow, Flag } from "./Findings";
import { SignalsView } from "./SignalsView";
import { AddToDatasetModal, ScorePanel } from "./SpanPanels";
import { SqlView } from "./SqlView";
import {
  CopyButton,
  Field,
  type LiveEvent,
  type LiveFeed,
  Pill,
  RECONNECT_MS,
  type ShowToast,
  Toast,
  copyTextToClipboard,
  downloadBlob,
  type ActionError,
  type AlertMessage,
  ErrorAlert,
  errorText,
  overlayOpen,
  useReconnect,
  useToast,
} from "./shared";
import {
  LOW_SCORE_BELOW,
  filterByLowScore,
  filterBySignal,
  severityTone,
  signalFacets,
  sortedBadges,
  traceFindings,
} from "./signals";
import {
  type ComputedSpan,
  MAX_SPAN_DEPTH,
  buildWaterfallSpans,
  foldSpans,
  isEmptyRecord,
} from "./spans";

type Route =
  | { readonly kind: "login" }
  | { readonly kind: "sessions" }
  | { readonly kind: "session"; readonly uid: string }
  | { readonly kind: "signals" }
  | { readonly kind: "evals" }
  | { readonly kind: "sql" }
  | { readonly kind: "failures" }
  | { readonly kind: "admin" };

type ZoomLevel = 1 | 2 | 4 | 8 | 16 | 32;
type SpanFilter = "all" | "tools" | "errors" | "redacted" | "empty" | "flagged";

interface MinimapSlot {
  readonly key: string;
  readonly x: number;
  readonly width: number;
  readonly tone: ComputedSpan["barTone"];
  readonly hasRedaction: boolean;
  readonly flagged: ComputedSpan | undefined;
  readonly selected: boolean;
  readonly span: ComputedSpan;
  readonly count: number;
}

const ZOOM_LEVELS: ReadonlyArray<ZoomLevel> = [1, 2, 4, 8, 16, 32];
const VIRTUALIZE_THRESHOLD = 150;
const OVERSCAN_ROWS = 24;
const SESSIONS_PER_PAGE = 120;
const EMPTY_SET: ReadonlySet<string> = new Set();

interface SessionFilters {
  readonly query: string;
  readonly harness: string;
  readonly actor: string;
  readonly repo: string;
  readonly onlyErrors: boolean;
  readonly onlySubAgents: boolean;
  readonly signal: string;
  readonly lowScore: boolean;
}

type Unfolded = ReadonlyMap<string, ReadonlyArray<ListedSession>>;

interface SessionRow {
  readonly key: string;
  readonly session: ListedSession;
  readonly depth: number;
}

function inFamilyOrder(
  topUid: string,
  below: ReadonlyArray<ListedSession>,
): ReadonlyArray<SessionRow> {
  const uids = new Set(below.map((s) => s.session_uid));
  const childrenOf = new Map<string, ListedSession[]>();
  for (const s of [...below].sort((a, b) => a.started_at.localeCompare(b.started_at))) {
    const parent = s.parent_session_uid;
    const under = parent && uids.has(parent) ? parent : topUid;
    childrenOf.set(under, [...(childrenOf.get(under) ?? []), s]);
  }
  const rows: SessionRow[] = [];
  const add = (parent: string, depth: number) => {
    const children = childrenOf.get(parent) ?? [];
    childrenOf.delete(parent);
    for (const session of children) {
      rows.push({ key: `${topUid}/${session.session_uid}`, session, depth });
      add(session.session_uid, depth + 1);
    }
  };
  add(topUid, 1);
  return rows;
}

function indentClass(depth: number): string {
  return depth > 0 ? `sub-${Math.min(depth, 3)}` : "";
}

function subAgentsText(count: number): string {
  return `${count.toLocaleString()} sub-agent${count === 1 ? "" : "s"}`;
}

function nameOf(s: SessionSummary): string {
  return s.title || s.external_session_id;
}

function Chevron({ open }: { readonly open: boolean }) {
  return (
    <svg className="chevron" viewBox="0 0 8 8" width="8" height="8" aria-hidden="true">
      <path d={open ? "M1 2.5 4 5.5 7 2.5" : "M2.5 1 5.5 4 2.5 7"} />
    </svg>
  );
}

interface SessionListSnapshot {
  readonly search: string;
  readonly sessions: ReadonlyArray<ListedSession>;
  readonly unfolded: Unfolded;
  readonly counts: Counted | null;
  readonly nextOffset: number;
  readonly hasMore: boolean;
  readonly selectedIdx: number;
  readonly scrollY: number;
}

function filtersFromSearch(search: string): SessionFilters {
  const params = new URLSearchParams(search);
  return {
    query: params.get("q") ?? "",
    harness: params.get("harness") ?? "",
    actor: params.get("actor") ?? "",
    repo: params.get("repo") ?? "",
    onlyErrors: params.get("has_error") === "true",
    onlySubAgents: params.get("kind") === "subagents",
    signal: params.get("signal") ?? "",
    lowScore: params.get("score") === "low",
  };
}

function filtersToParams(f: SessionFilters): URLSearchParams {
  const params = new URLSearchParams();
  if (f.query.trim()) params.set("q", f.query.trim());
  if (f.harness) params.set("harness", f.harness);
  if (f.actor.trim()) params.set("actor", f.actor.trim().replace(/^@/, ""));
  if (f.repo.trim()) params.set("repo", f.repo.trim());
  if (f.onlyErrors) params.set("has_error", "true");
  if (f.onlySubAgents) params.set("kind", "subagents");
  if (f.signal) params.set("signal", f.signal);
  if (f.lowScore) params.set("score", "low");
  return params;
}

function kindShown(f: SessionFilters): SessionKind {
  if (f.onlySubAgents) return "subagents";
  return f.query.trim() ? "any" : "main";
}

function sumCounts(
  a: ReadonlyArray<readonly [string, number]>,
  b: ReadonlyArray<readonly [string, number]>,
): ReadonlyArray<readonly [string, number]> {
  const sums = new Map(a);
  for (const [name, n] of b) sums.set(name, (sums.get(name) ?? 0) + n);
  return [...sums].sort((x, y) => y[1] - x[1]);
}

interface Counted extends SessionCounts {
  readonly kind: SessionKind;
  readonly query: string;
}

function countsOf(counts: Counted | null): KindCounts {
  if (!counts) return { total: 0, with_errors: 0, by_actor: [], by_harness: [], by_repo: [] };
  const { kind, main, sub_agents: sub } = counts;
  if (kind === "main") return main;
  if (kind === "subagents") return sub;
  return {
    total: main.total + sub.total,
    with_errors: main.with_errors + sub.with_errors,
    by_actor: sumCounts(main.by_actor, sub.by_actor),
    by_harness: sumCounts(main.by_harness, sub.by_harness),
    by_repo: sumCounts(main.by_repo, sub.by_repo),
  };
}

function isShortcutChord(ev: KeyboardEvent): boolean {
  return ev.defaultPrevented || ev.ctrlKey || ev.metaKey || ev.altKey || overlayOpen();
}

function dropButtonFocus() {
  const el = document.activeElement;
  if (el instanceof HTMLElement && el !== document.body) el.blur();
}

function focusTakesEnter(): boolean {
  return document.activeElement?.closest("button, a, [role=button]") != null;
}

function ExportLink({
  className = "btn",
  href,
  onProblem,
  children,
}: {
  readonly className?: string;
  readonly href: string;
  readonly onProblem: (message: AlertMessage | null) => void;
  readonly children: ReactNode;
}) {
  const onClick = (ev: ReactMouseEvent) => {
    ev.preventDefault();
    onProblem(null);
    void fetchExport(href)
      .then(({ filename, blob }) => downloadBlob(filename, blob))
      .catch((err) => onProblem(errorText(err, "Export failed.")));
  };
  return (
    <a className={className} href={href} download onClick={onClick}>
      {children}
    </a>
  );
}

function parseLocation(pathname: string): Route {
  if (pathname === "/login") return { kind: "login" };
  if (pathname === "/failures") return { kind: "failures" };
  if (pathname === "/signals") return { kind: "signals" };
  if (pathname === "/evals") return { kind: "evals" };
  if (pathname === "/sql") return { kind: "sql" };
  if (pathname === "/settings/admin") return { kind: "admin" };
  if (pathname.startsWith("/session/")) {
    const uid = decodeURIComponent(pathname.slice("/session/".length));
    if (uid.length > 0) return { kind: "session", uid };
  }
  return { kind: "sessions" };
}

function renderRedactedText(text: string): ReactNode {
  const parts = text.split(/(\[REDACTED:[a-z0-9_]+[:#][0-9a-f]{4,16}\])/g);
  return parts.map((part, idx) =>
    /^\[REDACTED:[a-z0-9_]+[:#][0-9a-f]{4,16}\]$/.test(part) ? (
      <span key={idx} className="redact-pill">
        {part}
      </span>
    ) : (
      <span key={idx}>{part}</span>
    ),
  );
}

function computeCachePct(s: SessionSummary): number | null {
  const denom = s.input_tokens + s.cache_read_tokens;
  if (denom <= 0) return null;
  return Math.round((s.cache_read_tokens / denom) * 100);
}

function formatCachePct(s: SessionSummary): string {
  const pct = computeCachePct(s);
  return pct === null ? "-" : `${pct}%`;
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

function shortRepo(slug: string | null): string {
  if (!slug) return "-";
  const withoutScheme = slug.startsWith("https://")
    ? slug.slice(8)
    : slug.startsWith("http://")
      ? slug.slice(7)
      : slug;
  return withoutScheme.startsWith("github.com/") ? withoutScheme.slice(11) : withoutScheme;
}

function formatPrettyJson(raw: string): string {
  try {
    return JSON.stringify(JSON.parse(raw), null, 2);
  } catch {
    return raw;
  }
}

type JsonPart = Readonly<Record<string, unknown>>;

function jsonPart(value: unknown): JsonPart {
  return typeof value === "object" && value !== null ? (value as JsonPart) : {};
}

function textsIn(content: unknown): string | null {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return null;
  const texts = content.map((c) => jsonPart(c).text).filter((t) => typeof t === "string" && t !== "");
  return texts.length > 0 ? texts.join("\n") : null;
}

const CUT_AFTER_CHARS = 512;

// why: only these two readers keep the start of a tool's output, and one step for all of an entry
function wholeText(ev: StoredEvent, harness: string): string {
  const isCut =
    (harness === "claude-code" || harness === "codex") &&
    ev.event_kind === "tool_result" &&
    ev.text_body.length > CUT_AFTER_CHARS &&
    ev.text_body.includes("…");
  if (!isCut || !ev.raw_verbatim_json) return ev.text_body;
  try {
    const raw = jsonPart(JSON.parse(ev.raw_verbatim_json));
    const blocks = jsonPart(raw.message).content;
    if (!Array.isArray(blocks)) return textsIn(jsonPart(raw.payload).output) || ev.text_body;
    const parts = blocks.map((b) => {
      const { type, content, text } = jsonPart(b);
      return type === "tool_result" ? textsIn(content) : type === "text" ? textsIn(text) : null;
    });
    return parts.includes(null) ? ev.text_body : parts.join("\n") || ev.text_body;
  } catch {
    return ev.text_body;
  }
}

const DRAW_IN_BLOCKS_AFTER_CHARS = 64 * 1024;

// why: with text that isn't drawn yet, Safari copies too little and Firefox and Safari scroll past what they found
const CAN_DRAW_IN_BLOCKS = navigator.userAgent.includes("Chrome/");

// why: Chrome copies the style of the blocks along, and where it is pasted the text outside the view counts as missing
function giveOnlyPlainText(ev: ClipboardEvent | DragEvent): void {
  const picked = document.getSelection();
  const box = document.querySelector(".event-body-block")?.parentElement;
  if (!picked || picked.isCollapsed || !box || !picked.containsNode(box, true)) return;
  if (ev instanceof DragEvent) {
    ev.dataTransfer?.clearData("text/html");
    return;
  }
  ev.clipboardData?.setData("text/plain", picked.toString());
  ev.preventDefault();
}

// why: the browser lays out only the blocks in view, so a very long output opens without freezing the tab
const OutputText = memo(function OutputText({ text }: { readonly text: string }) {
  const inBlocks = CAN_DRAW_IN_BLOCKS && text.length > DRAW_IN_BLOCKS_AFTER_CHARS;
  useEffect(() => {
    if (!inBlocks) return;
    document.addEventListener("copy", giveOnlyPlainText);
    document.addEventListener("dragstart", giveOnlyPlainText);
    return () => {
      document.removeEventListener("copy", giveOnlyPlainText);
      document.removeEventListener("dragstart", giveOnlyPlainText);
    };
  }, [inBlocks]);
  if (!inBlocks) return renderRedactedText(text);
  return outputBlocks(text).map((block, idx) => (
    <div key={idx} className="event-body-block">
      {renderRedactedText(block)}
    </div>
  ));
});

// why: Chrome leaves a line of a few million characters blank unless it comes in pieces
const RawJson = memo(function RawJson({ raw }: { readonly raw: string }) {
  return jsonPieces(formatPrettyJson(raw)).map((piece, idx) => <span key={idx}>{piece}</span>);
});

function emptyRecordsHidden(count: number): string {
  return `${count.toLocaleString()} empty record${count === 1 ? "" : "s"} hidden`;
}

function buildMinimapSlots(
  spans: ReadonlyArray<ComputedSpan>,
  selectedUid: string | null,
  flaggedEvents: ReadonlyMap<string, unknown>,
): ReadonlyArray<MinimapSlot> {
  if (spans.length === 0) return [];
  const maxBuckets = 240;
  const bucketCount = Math.min(spans.length, maxBuckets);
  const slotWidth = 1000 / bucketCount;
  const slots: MinimapSlot[] = [];

  for (let b = 0; b < bucketCount; b += 1) {
    const startIdx = Math.floor((b * spans.length) / bucketCount);
    const endIdx = Math.max(startIdx + 1, Math.floor(((b + 1) * spans.length) / bucketCount));
    let chosen = spans[startIdx]!;
    let hasRedaction = false;
    let flagged: ComputedSpan | undefined;
    let selected = false;

    for (let i = startIdx; i < endIdx; i += 1) {
      const candidate = spans[i]!;
      if (!flagged && flaggedEvents.has(candidate.event.event_uid)) flagged = candidate;
      if (candidate.event.redaction_count > 0) hasRedaction = true;
      if (candidate.event.event_uid === selectedUid) {
        selected = true;
        chosen = candidate;
      } else if (!selected && candidate.barTone === "err" && chosen.barTone !== "err") {
        chosen = candidate;
      }
    }

    slots.push({
      key: `${b}-${chosen.event.event_uid}`,
      x: b * slotWidth,
      width: Math.max(2, slotWidth - (bucketCount > 80 ? 0.5 : 1.5)),
      tone: chosen.barTone,
      hasRedaction,
      flagged,
      selected,
      span: chosen,
      count: endIdx - startIdx,
    });
  }
  return slots;
}

export const SIGNED_OUT_KEY = "tapekeep-signed-out";

const LIVE_PAUSED_KEY = "tapekeep-live-tail";
const LIVE_POLL_MS = 10000;

type LiveState = "live" | "connecting" | "reconnecting" | "polling" | "paused";

function livePauseStored(): boolean {
  try {
    return window.localStorage.getItem(LIVE_PAUSED_KEY) === "paused";
  } catch {
    return false;
  }
}

function useLiveTail(signedIn: boolean): {
  readonly state: LiveState;
  readonly toggle: () => void;
  readonly feed: LiveFeed;
} {
  const [paused, setPaused] = useState(livePauseStored);
  const [status, setStatus] = useState<LiveTailStatus>("connecting");
  const listeners = useRef(new Set<(event: LiveEvent) => void>());
  const feed = useMemo<LiveFeed>(
    () => ({
      subscribe(listener) {
        listeners.current.add(listener);
        return () => {
          listeners.current.delete(listener);
        };
      },
    }),
    [],
  );

  useEffect(() => {
    if (!signedIn || paused) return;
    const tell = (event: LiveEvent) => {
      const subscribers = [...listeners.current];
      for (const listener of subscribers) listener(event);
    };
    let pollTimer = 0;
    const tail = openLiveTail({
      onEvent: tell,
      onStatus: (next) => {
        setStatus(next);
        // why: an older tapekeepd has no stream and a busy one answers 503 to one more, so the console reads again on a timer until a stream is open
        const reads = next === "unsupported" || next === "reconnecting";
        if (reads && pollTimer === 0) {
          pollTimer = window.setInterval(() => {
            if (!document.hidden) tell({ type: "poll" });
          }, LIVE_POLL_MS);
        } else if (!reads && pollTimer !== 0) {
          window.clearInterval(pollTimer);
          pollTimer = 0;
          // why: the stream has no event ids, so what happened while it was closed is never sent again
          if (next === "live") tell({ type: "poll" });
        }
      },
    });
    return () => {
      tail.close();
      window.clearInterval(pollTimer);
    };
  }, [signedIn, paused]);

  const toggle = useCallback(() => {
    const next = !paused;
    try {
      window.localStorage.setItem(LIVE_PAUSED_KEY, next ? "paused" : "live");
    } catch {
      // why: private browsing or full storage must not stop the pill from working for this visit
    }
    setPaused(next);
  }, [paused]);

  const state: LiveState = paused
    ? "paused"
    : status === "live"
      ? "live"
      : status === "unsupported"
        ? "polling"
        : status === "connecting"
          ? "connecting"
          : "reconnecting";
  return { state, toggle, feed };
}

const LIVE_TEXT: Readonly<Record<LiveState, { readonly label: string; readonly title: string }>> = {
  live: {
    label: "LIVE",
    title: "Live browser stream connected to server. Click to pause.",
  },
  connecting: { label: "CONNECTING", title: "Opening the live stream. Click to pause." },
  reconnecting: {
    label: "RECONNECTING",
    title:
      "The live stream is not open (it dropped, or the server has no room for one more) and the console is trying again. Until then it reads the list again every 10 seconds. Click to pause.",
  },
  polling: {
    label: "LIVE · POLL",
    title:
      "This tapekeepd has no /v1/stream, so the console reads the list again every 10 seconds. Click to pause.",
  },
  paused: { label: "PAUSED", title: "Live tail is paused. Click to resume." },
};

function LivePill({ state, onToggle }: { readonly state: LiveState; readonly onToggle: () => void }) {
  const text = LIVE_TEXT[state];
  return (
    <div className="tb-live">
      <button
        type="button"
        className={`live-pill live-pill-${state}`}
        aria-pressed={state !== "paused"}
        aria-label={`Live tail: ${text.label}`}
        title={text.title}
        onClick={onToggle}
      >
        <span className="live-dot" aria-hidden="true" />
        <span>{text.label}</span>
        <span className="live-host">· {window.location.host}</span>
      </button>
    </div>
  );
}

export function App() {
  const [route, setRoute] = useState<Route>(() => parseLocation(window.location.pathname));
  const [me, setMe] = useState<PrincipalInfo | null>(null);
  const [stats, setStats] = useState<ArchiveStats | null>(null);
  const [authChecked, setAuthChecked] = useState(false);
  const [expired, setExpired] = useState(false);
  const [notice, setNotice] = useState<AlertMessage | null>(null);
  const [signalRules, setSignalRules] = useState<ReadonlyArray<SignalRule> | null>(null);
  const [datasetCount, setDatasetCount] = useState<number | null>(null);
  const { toast, showToast } = useToast();
  const live = useLiveTail(me !== null);
  const collectors = useCollectors(me?.actor_handle, live.feed);
  const self = collectors?.self;
  const listSnapshot = useRef<SessionListSnapshot | null>(null);
  const restoreList = useRef(false);
  const lastPerson = useRef<string | null>(null);
  const [theme, setTheme] = useState<"light" | "dark">(() => {
    const saved = window.localStorage.getItem("tapekeep-console-theme");
    if (saved === "light" || saved === "dark") return saved;
    return "light";
  });

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
    window.localStorage.setItem("tapekeep-console-theme", theme);
  }, [theme]);

  const navigate = useCallback((path: string) => {
    const target = new URL(path, window.location.origin);
    if (window.location.pathname !== target.pathname) {
      window.history.pushState({}, "", path);
    }
    restoreList.current = false;
    setNotice(null);
    setRoute(parseLocation(target.pathname));
  }, []);

  useEffect(() => {
    setSignInExpiredHandler(() => {
      setExpired(true);
      setMe(null);
    });
    return () => setSignInExpiredHandler(() => {});
  }, []);

  useEffect(() => {
    const onPop = () => {
      restoreList.current = true;
      setNotice(null);
      setRoute(parseLocation(window.location.pathname));
    };
    window.addEventListener("popstate", onPop);
    return () => window.removeEventListener("popstate", onPop);
  }, []);

  const refreshStats = useCallback(async () => {
    try {
      setStats(await fetchStats());
    } catch {
      setStats(null);
    }
  }, []);

  // why: an older tapekeepd answers 404 for both, and then the tabs simply show no count
  const refreshSignals = useCallback(async () => {
    try {
      setSignalRules(await fetchSignals());
    } catch {
      setSignalRules(null);
    }
  }, []);

  const refreshDatasets = useCallback(async () => {
    try {
      setDatasetCount((await fetchDatasets()).length);
    } catch {
      setDatasetCount(null);
    }
  }, []);

  const refreshAuth = useCallback(async () => {
    try {
      const info = await fetchMe();
      // why: after an expired sign-in somebody else may sign in in this tab, and the kept list shows private titles
      if (lastPerson.current !== info.actor_handle) {
        listSnapshot.current = null;
        setStats(null);
        setSignalRules(null);
        setDatasetCount(null);
      }
      lastPerson.current = info.actor_handle;
      setMe(info);
      setExpired(false);
      void refreshStats();
      void refreshSignals();
      void refreshDatasets();
    } catch {
      setExpired(false);
      setMe(null);
      setStats(null);
      setSignalRules(null);
      setDatasetCount(null);
      if (window.location.pathname !== "/login") {
        window.history.replaceState({}, "", "/login");
        setRoute({ kind: "login" });
      }
    } finally {
      setAuthChecked(true);
    }
  }, [refreshStats, refreshSignals, refreshDatasets]);

  useEffect(() => {
    void refreshAuth();
  }, [refreshAuth]);

  useEffect(() => {
    let statsTimer = 0;
    let signalsTimer = 0;
    // why: a signal hit names only the trace's id, and the trace's own event a moment earlier carried its title
    const titles = new Map<string, string>();
    const off = live.feed.subscribe((event) => {
      if (event.type === "trace_ingested" && event.data.title) {
        if (titles.size >= 200) titles.clear();
        titles.set(event.data.session_uid, event.data.title);
      }
      if (event.type === "signal_hit") {
        const title = titles.get(event.data.session_uid);
        showToast(
          `Signal ${event.data.signal_name} fired on ${title ? `"${title}"` : shortUid(event.data.session_uid)}`,
        );
        if (signalsTimer === 0) {
          signalsTimer = window.setTimeout(() => {
            signalsTimer = 0;
            void refreshSignals();
          }, 1500);
        }
      } else if ((event.type === "trace_ingested" || event.type === "poll") && statsTimer === 0) {
        statsTimer = window.setTimeout(() => {
          statsTimer = 0;
          void refreshStats();
        }, 2000);
      }
    });
    return () => {
      off();
      window.clearTimeout(statsTimer);
      window.clearTimeout(signalsTimer);
    };
  }, [live.feed, refreshStats, refreshSignals, showToast]);

  const handleOpenSession = useCallback(
    (uid: string) => navigate(`/session/${encodeURIComponent(uid)}`),
    [navigate],
  );

  const handleBackToSessions = useCallback(() => {
    navigate(`/sessions${listSnapshot.current?.search ?? ""}`);
    restoreList.current = true;
  }, [navigate]);

  const handleLeaveList = useCallback((snapshot: SessionListSnapshot) => {
    listSnapshot.current = snapshot;
  }, []);

  const handleListRefreshed = useCallback(() => {
    listSnapshot.current = null;
    void refreshStats();
  }, [refreshStats]);

  const handleLogout = async () => {
    try {
      await logoutSession();
    } catch (err) {
      setNotice(errorText(err, "Sign out failed. You are still signed in."));
      return;
    }
    listSnapshot.current = null;
    setMe(null);
    setStats(null);
    setSignalRules(null);
    setDatasetCount(null);
    navigate("/login");
    // why: this fails when the browser's storage is full, so this page has to be cleared before it
    window.localStorage.setItem(SIGNED_OUT_KEY, String(Date.now()));
  };

  const overallCachePct = useMemo(() => {
    if (!stats) return "-";
    const denom = stats.total_input_tokens + stats.total_cache_read_tokens;
    return denom > 0 ? `${Math.round((stats.total_cache_read_tokens / denom) * 100)}%` : "-";
  }, [stats]);

  const handleViewSignalTraces = useCallback(
    (name: string) => navigate(`/sessions?signal=${encodeURIComponent(name)}`),
    [navigate],
  );

  const hits24h = useMemo(
    () => (signalRules ?? []).reduce((sum, rule) => sum + (rule.enabled ? rule.hits_24h : 0), 0),
    [signalRules],
  );

  if (!authChecked) {
    return (
      <div className="boot-screen">
        <div className="empty-state">Loading Tapekeep archive console...</div>
      </div>
    );
  }

  if (!me || route.kind === "login") {
    return (
      <LoginView
        theme={theme}
        onToggleTheme={() => setTheme((prev) => (prev === "dark" ? "light" : "dark"))}
        expired={expired}
        onLoggedIn={async () => {
          await refreshAuth();
          if (parseLocation(window.location.pathname).kind === "login") navigate("/sessions");
        }}
      />
    );
  }

  return (
    <div className="app-root">
      <header className="topbar">
        <div className="topbar-left">
          <span className="brand-mark">
            <img
              src="/assets/mark.svg"
              alt=""
              width="22"
              height="22"
              className="brand-icon brand-icon-light"
            />
            <img
              src="/assets/mark-dark.svg"
              alt=""
              width="22"
              height="22"
              className="brand-icon brand-icon-dark"
            />
            tapekeep
          </span>
          <button
            type="button"
            className="nav-tab"
            aria-current={route.kind === "sessions" || route.kind === "session" ? "page" : undefined}
            onClick={() => navigate("/sessions")}
          >
            Traces
          </button>
          <button
            type="button"
            className="nav-tab"
            aria-current={route.kind === "signals" ? "page" : undefined}
            onClick={() => navigate("/signals")}
          >
            Signals
            {signalRules ? (
              <span
                className={hits24h > 0 ? "tab-count tab-count-alert" : "tab-count"}
                title={`${hits24h.toLocaleString()} signal hits in the last 24 hours`}
              >
                {hits24h.toLocaleString()}
              </span>
            ) : null}
          </button>
          <button
            type="button"
            className="nav-tab"
            aria-current={route.kind === "evals" ? "page" : undefined}
            onClick={() => navigate("/evals")}
          >
            Evals &amp; Datasets
            {datasetCount !== null ? (
              <span className="tab-count" title={`${datasetCount.toLocaleString()} datasets`}>
                {datasetCount.toLocaleString()}
              </span>
            ) : null}
          </button>
          <button
            type="button"
            className="nav-tab"
            aria-current={route.kind === "sql" ? "page" : undefined}
            onClick={() => navigate("/sql")}
          >
            SQL &amp; Dashboards
          </button>
          <button
            type="button"
            className="nav-tab"
            aria-current={route.kind === "failures" ? "page" : undefined}
            onClick={() => navigate("/failures")}
          >
            Failures
          </button>
          {me.can_manage ? (
            <button
              type="button"
              className="nav-tab"
              aria-current={route.kind === "admin" ? "page" : undefined}
              onClick={() => navigate("/settings/admin")}
            >
              Admin
            </button>
          ) : null}
        </div>
        <div className="topbar-right">
          {self ? (
            <span className="collector-pill" data-state={self.state} title={self.title}>
              <span className="collector-dot" aria-hidden="true" />
              {self.label}
            </span>
          ) : null}
          <LivePill state={live.state} onToggle={live.toggle} />
          {stats ? (
            <div className="kpi-ticker" aria-label="Archive summary metrics">
              <span>
                <strong>{stats.session_count.toLocaleString()}</strong> sess
              </span>
              <span>
                <strong>{stats.event_count.toLocaleString()}</strong> ev
              </span>
              <span>
                <strong>{overallCachePct}</strong> cache
              </span>
              <span className={stats.error_count > 0 ? "kpi-err" : undefined}>
                <strong>{stats.error_count.toLocaleString()}</strong> err
              </span>
              <span>
                <strong>{formatBytes(stats.total_raw_compressed_bytes)}</strong> zstd
              </span>
            </div>
          ) : null}
          <span className="tb-meta">
            {me.actor_handle} ({me.role})
          </span>
          <span className="tb-meta tb-backend">{me.backend}</span>
          <button
            type="button"
            className="tb-action"
            onClick={() => setTheme((prev) => (prev === "dark" ? "light" : "dark"))}
          >
            {theme === "dark" ? "Light" : "Dark"}
          </button>
          <button type="button" className="tb-action" onClick={() => void handleLogout()}>
            Sign out
          </button>
        </div>
      </header>

      <main className="app-main">
        <ErrorAlert error={notice} />
        {route.kind === "sessions" ? (
          <SessionsView
            onOpen={handleOpenSession}
            onRefreshed={handleListRefreshed}
            restored={restoreList.current ? listSnapshot.current : null}
            onLeave={handleLeaveList}
            onProblem={setNotice}
            live={live.feed}
            signalRules={signalRules}
            collectors={collectors}
          />
        ) : null}
        {route.kind === "session" ? (
          <SessionDetailView
            key={route.uid}
            signalRules={signalRules}
            uid={route.uid}
            onOpen={handleOpenSession}
            onBack={handleBackToSessions}
            onProblem={setNotice}
            live={live.feed}
            showToast={showToast}
            onDatasetsChanged={refreshDatasets}
          />
        ) : null}
        {route.kind === "signals" ? (
          <SignalsView
            canManage={me.can_manage}
            live={live.feed}
            onViewTraces={handleViewSignalTraces}
            onOpenSession={handleOpenSession}
            onChanged={setSignalRules}
            showToast={showToast}
          />
        ) : null}
        {route.kind === "evals" ? (
          <EvalsView
            onOpenSession={handleOpenSession}
            onChanged={setDatasetCount}
            showToast={showToast}
          />
        ) : null}
        {route.kind === "sql" ? <SqlView backend={me.backend} /> : null}
        {route.kind === "failures" ? (
          <div className="shell-stage">
            <div className="shell-tracks" aria-hidden="true">
              <div className="shell-track shell-track-left" />
              <div className="shell-track shell-track-right" />
            </div>
            <div className="shell">
              <FailuresView onProblem={setNotice} />
            </div>
          </div>
        ) : null}
        {route.kind === "admin" ? (
          <div className="shell-stage">
            <div className="shell-tracks" aria-hidden="true">
              <div className="shell-track shell-track-left" />
              <div className="shell-track shell-track-right" />
            </div>
            <div className="shell">
              <AdminView />
            </div>
          </div>
        ) : null}
      </main>
      <Toast toast={toast} />
    </div>
  );
}

function LoginView({
  theme,
  expired,
  onToggleTheme,
  onLoggedIn,
}: {
  readonly theme: "light" | "dark";
  readonly expired: boolean;
  readonly onToggleTheme: () => void;
  readonly onLoggedIn: () => Promise<void>;
}) {
  const [handle, setHandle] = useState("");
  const [password, setPassword] = useState("");
  const [showPassword, setShowPassword] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(
    expired ? "Your sign-in has expired. Sign in again to carry on where you were." : null,
  );
  const [busy, setBusy] = useState(false);

  const onSubmit = async (ev: FormEvent) => {
    ev.preventDefault();
    setError(null);
    setBusy(true);
    try {
      await loginWithPassword(handle.trim(), password);
      await onLoggedIn();
    } catch (err) {
      setError(errorText(err, "Sign in failed. Verify tapekeepd is running."));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="login-page">
      <div className="login-tracks" aria-hidden="true">
        <div className="login-track login-track-left" />
        <div className="login-track login-track-right" />
      </div>

      <header className="login-header">
        <div className="login-wrap login-header-inner">
          <div className="login-brand">
            <img
              src="/assets/mark.svg"
              alt=""
              width="26"
              height="26"
              className="brand-icon brand-icon-lg brand-icon-light"
            />
            <img
              src="/assets/mark-dark.svg"
              alt=""
              width="26"
              height="26"
              className="brand-icon brand-icon-lg brand-icon-dark"
            />
            <span className="login-brand-name">tapekeep</span>
            <span className="badge badge-accent">Archive Console</span>
          </div>
          <div className="login-header-actions">
            <span className="login-status-pill">
              <span className="status-dot" aria-hidden="true" />
              Local &amp; VPC Vault
            </span>
            <button
              type="button"
              className="login-theme-btn"
              onClick={onToggleTheme}
              aria-label="Toggle light or dark theme"
            >
              {theme === "dark" ? "Light" : "Dark"}
            </button>
          </div>
        </div>
      </header>

      <div className="login-seam" aria-hidden="true">
        <div className="login-wrap login-seam-inner" />
      </div>

      <main className="login-main">
        <div className="login-wrap login-grid">
          <section className="login-showcase" aria-label="Tapekeep archive overview">
            <div className="login-showcase-top">
              <div className="login-hero-mark" aria-hidden="true">
                <img
                  src="/assets/mark.svg"
                  alt=""
                  width="36"
                  height="36"
                  className="brand-icon-xl brand-icon-light"
                />
                <img
                  src="/assets/mark-dark.svg"
                  alt=""
                  width="36"
                  height="36"
                  className="brand-icon-xl brand-icon-dark"
                />
              </div>
              <h1 className="login-title">
                Welcome to your <span className="login-title-accent">trace vault.</span>
              </h1>
              <p className="login-lead">
                Search, inspect, and export redacted coding-agent sessions from Claude Code, Codex,
                Cursor, GitHub Copilot, Gemini CLI, OpenCode, Cline/Roo/Kilo, Amp, Goose, and Pi in
                one place.
              </p>

              <div className="login-spec-card">
                <div className="login-spec-head">
                  <span>VAULT PIPELINE</span>
                  <span className="login-spec-ok">CLIENT-SIDE REDACTED</span>
                </div>
                <div className="login-spec-rows">
                  <div className="login-spec-row">
                    <span className="login-spec-num">01</span>
                    <span className="login-spec-key">Redaction</span>
                    <span className="login-spec-val">Secrets scrubbed on laptops before upload</span>
                  </div>
                  <div className="login-spec-row">
                    <span className="login-spec-num">02</span>
                    <span className="login-spec-key">Storage</span>
                    <span className="login-spec-val">SQLite WAL / PostgreSQL + raw zstd vault</span>
                  </div>
                  <div className="login-spec-row">
                    <span className="login-spec-num">03</span>
                    <span className="login-spec-key">Exports</span>
                    <span className="login-spec-val">Parquet, JSONL, Eval cases, and MCP read-only</span>
                  </div>
                </div>
              </div>
            </div>

            <div className="login-meta-rail">
              <div className="login-meta-cell">
                <span>Auth</span>
                <strong>Argon2id + HttpOnly</strong>
              </div>
              <div className="login-meta-cell">
                <span>Audit</span>
                <strong>Sign-ins, tokens, exports</strong>
              </div>
              <div className="login-meta-cell">
                <span>License</span>
                <strong>Apache-2.0 OSS</strong>
              </div>
            </div>
          </section>

          <section className="login-panel" aria-label="Sign in">
            <div className="login-panel-inner">
              <div className="login-panel-head">
                <h2 className="login-form-title">Sign in to console</h2>
                <p className="login-form-sub">
                  Use the username and password from your Tapekeep setup or your team.
                </p>
              </div>

              <ErrorAlert error={error} />

              <form
                method="POST"
                action="/login"
                className="login-form"
                onSubmit={(e) => void onSubmit(e)}
              >
                <label className="field-label">
                  <span>Username</span>
                  <input
                    className="input login-input"
                    name="handle"
                    value={handle}
                    onChange={(e) => setHandle(e.target.value)}
                    autoComplete="username"
                    autoFocus
                    required
                  />
                </label>

                <label className="field-label">
                  <span>Password</span>
                  <div className="password-wrap">
                    <input
                      className="input login-input password-input"
                      type={showPassword ? "text" : "password"}
                      name="password"
                      placeholder="Enter your password"
                      value={password}
                      onChange={(e) => setPassword(e.target.value)}
                      autoComplete="current-password"
                      required
                    />
                    <button
                      type="button"
                      className="password-toggle"
                      onClick={() => setShowPassword((v) => !v)}
                      aria-label={showPassword ? "Hide password" : "Show password"}
                    >
                      {showPassword ? "Hide" : "Show"}
                    </button>
                  </div>
                </label>

                <button type="submit" className="btn btn-primary login-submit" disabled={busy}>
                  {busy ? "Signing in..." : "Sign in to archive"}
                </button>
              </form>

              <div className="login-recovery">
                <div className="login-recovery-title">Locked out or rotating credentials?</div>
                <pre className="login-recovery-cmd">
                  <code>
                    tapekeepd --db ~/.local/state/tapekeep/local-archive.db reset-password{" "}
                    <span>--handle &lt;name&gt;</span> <span>--password &lt;new&gt;</span>
                  </code>
                </pre>
                <p className="login-recovery-note">
                  Run it on the machine that holds the archive. That path is the one{" "}
                  <code>tapekeep up</code> uses; a team server has its own <code>--db</code> path or{" "}
                  <code>--postgres-url</code>.
                </p>
                <p className="login-recovery-note">
                  Connecting a developer laptop or CI runner? Use a scoped ingest token with{" "}
                  <code>tapekeep connect</code>.
                </p>
              </div>
            </div>
          </section>
        </div>
      </main>

      <div className="login-seam" aria-hidden="true">
        <div className="login-wrap login-seam-inner" />
      </div>

      <footer className="login-footer">
        <div className="login-wrap login-footer-inner">
          <span>Tapekeep Archive Console</span>
          <div className="login-footer-links">
            <span>Zero unredacted bytes leave developer machines</span>
            <a href="https://tapekeep.dev/docs" rel="noopener noreferrer">
              Docs
            </a>
            <a href="https://tapekeep.dev" rel="noopener noreferrer">
              tapekeep.dev
            </a>
          </div>
        </div>
      </footer>
    </div>
  );
}

interface RowActions {
  readonly open: (uid: string, idx: number) => void;
  readonly fold: (uid: string, idx: number, open: boolean) => void;
}

const BADGES_PER_ROW = 2;

function sessionDurationMs(s: SessionSummary): number | null {
  if (isNumber(s.duration_ms) && s.duration_ms >= 0) return s.duration_ms;
  const ms = Date.parse(s.ended_at) - Date.parse(s.started_at);
  return Number.isFinite(ms) && ms >= 0 ? ms : null;
}

// why: an older tapekeepd sends none of these, and three empty columns would only take room from the titles
function hasObservability(s: SessionSummary): boolean {
  return s.signals !== undefined || isNumber(s.avg_score) || isNumber(s.cost_usd);
}

// why: a chat can unfold thousands of rows, and a key press must not draw all of them again
const SessionListRow = memo(function SessionListRow({
  session: s,
  depth,
  idx,
  selected,
  unfolded,
  wide,
  fresh,
  actions,
  onActor,
  onSignal,
}: {
  readonly session: ListedSession;
  readonly depth: number;
  readonly idx: number;
  readonly selected: boolean;
  readonly unfolded: boolean;
  readonly wide: boolean;
  readonly fresh: boolean;
  readonly actions: { readonly current: RowActions };
  readonly onActor: (handle: string) => void;
  readonly onSignal: (name: string) => void;
}) {
  const cachePct = computeCachePct(s);
  const badges = wide ? sortedBadges(s.signals) : [];
  const duration = wide ? sessionDurationMs(s) : null;
  const chat = depth === 0 ? s.parents[0] : undefined;
  const foldable = depth === 0 && s.sub_agents > 0;
  const inFamily = foldable || depth > 0 || chat !== undefined;
  return (
    <tr
      className={fresh ? "row-fresh" : undefined}
      data-selected={selected ? "true" : "false"}
      onClick={() => actions.current.open(s.session_uid, idx)}
    >
      <td title={`${s.title || s.external_session_id} (${s.visibility})`}>
        <span className={inFamily ? `sess-cell ${indentClass(depth)}` : undefined}>
          <span
            className={
              s.error_count > 0 ? "status-dot status-dot-err" : "status-dot"
            }
          />
          <span className="sess-title">{nameOf(s)}</span>
          {chat ? (
            <span className="sess-model sess-chat" title={chat.title}>
              in {chat.title}
            </span>
          ) : s.primary_model ? (
            <span className={foldable ? "sess-model sess-model-wide" : "sess-model"}>
              {s.primary_model}
            </span>
          ) : null}
          {foldable ? (
            <button
              type="button"
              className="dev-link sess-subs"
              aria-expanded={unfolded}
              onClick={(ev) => {
                ev.stopPropagation();
                actions.current.fold(s.session_uid, idx, !unfolded);
              }}
            >
              {subAgentsText(s.sub_agents)}
              {s.sub_agent_errors > 0 ? (
                <span className="sub-err">
                  {s.sub_agent_errors.toLocaleString()} err
                </span>
              ) : null}
              <Chevron open={unfolded} />
            </button>
          ) : null}
        </span>
      </td>
      <td>
        <button
          type="button"
          className="dev-link"
          onClick={(ev) => {
            ev.stopPropagation();
            onActor(s.actor_handle);
          }}
          title={`Filter sessions by @${s.actor_handle}`}
        >
          @{s.actor_handle}
        </button>
      </td>
      <td>
        <span className="badge">{s.harness}</span>
      </td>
      <td className="mono muted" title={s.repo_slug ?? "-"}>
        {shortRepo(s.repo_slug)}
      </td>
      {wide ? (
        <>
          <td>
            {badges.length === 0 ? (
              <span className="muted">{s.signals ? "clean" : "-"}</span>
            ) : (
              <span className="pill-row pill-row-tight">
                {badges.slice(0, BADGES_PER_ROW).map((badge) => (
                  <button
                    key={badge.name}
                    type="button"
                    className={`pill pill-btn pill-${severityTone(badge.severity)}`}
                    title={`${badge.name}: ${badge.count} hit${badge.count === 1 ? "" : "s"} (${badge.severity}). Click to show only traces with this signal.`}
                    onClick={(ev) => {
                      ev.stopPropagation();
                      onSignal(badge.name);
                    }}
                  >
                    {badge.name}
                    {badge.count > 1 ? ` ×${badge.count}` : ""}
                  </button>
                ))}
                {badges.length > BADGES_PER_ROW ? (
                  <span
                    className="pill"
                    title={badges
                      .slice(BADGES_PER_ROW)
                      .map((badge) => badge.name)
                      .join(", ")}
                  >
                    +{badges.length - BADGES_PER_ROW}
                  </span>
                ) : null}
              </span>
            )}
          </td>
          <td>
            {isNumber(s.avg_score) ? (
              <Pill tone={scoreTone(s.avg_score)} title="Average of the scores on this trace">
                {formatScore(s.avg_score)}
              </Pill>
            ) : (
              <span className="muted">-</span>
            )}
          </td>
          <td className="num-cell">{duration === null ? "-" : formatDurationMs(duration)}</td>
        </>
      ) : null}
      <td className="num-cell">{s.event_count}</td>
      <td>
        <span className="cache-inline">
          {cachePct !== null ? (
            <svg
              className="cache-svg"
              viewBox="0 0 100 6"
              width="34"
              height="6"
              aria-hidden="true"
            >
              <rect className="cache-track" x="0" y="0" width="100" height="6" rx="2" />
              <rect
                className="cache-fill"
                x="0"
                y="0"
                width={cachePct}
                height="6"
                rx="2"
              />
            </svg>
          ) : null}
          <span>
            {formatCachePct(s)}
            {wide && isNumber(s.cost_usd) ? <> · <Cost record={s} /></> : null}
          </span>
        </span>
      </td>
      <td className="num-cell">
        {s.error_count > 0 ? (
          <span className="badge badge-danger">{s.error_count}</span>
        ) : (
          <span className="muted">0</span>
        )}
      </td>
      <td className="num-cell muted" title={s.ended_at}>
        {formatRelativeAge(s.ended_at)}
      </td>
    </tr>
  );
});

function SessionsView({
  onOpen,
  onRefreshed,
  restored,
  onLeave,
  onProblem,
  live,
  signalRules,
  collectors,
}: {
  readonly onOpen: (uid: string) => void;
  readonly onRefreshed: () => void;
  readonly restored: SessionListSnapshot | null;
  readonly onLeave: (snapshot: SessionListSnapshot) => void;
  readonly onProblem: (message: AlertMessage | null) => void;
  readonly live: LiveFeed;
  readonly signalRules: ReadonlyArray<SignalRule> | null;
  readonly collectors: ReturnType<typeof useCollectors>;
}) {
  const [initial] = useState(() => filtersFromSearch(window.location.search));
  const [snapshot] = useState(() =>
    restored && restored.search === window.location.search ? restored : null,
  );
  const [sessions, setSessions] = useState(snapshot?.sessions ?? []);
  const [unfolded, setUnfolded] = useState<Unfolded>(snapshot?.unfolded ?? new Map());
  const [counts, setCounts] = useState(snapshot?.counts ?? null);
  const [nextOffset, setNextOffset] = useState(snapshot?.nextOffset ?? 0);
  const [hasMore, setHasMore] = useState(snapshot?.hasMore ?? false);
  const [query, setQuery] = useState(initial.query);
  const [harness, setHarness] = useState(initial.harness);
  const [actor, setActor] = useState(initial.actor);
  const [repo, setRepo] = useState(initial.repo);
  const [onlyErrors, setOnlyErrors] = useState(initial.onlyErrors);
  const [onlySubAgents, setOnlySubAgents] = useState(initial.onlySubAgents);
  const [signal, setSignal] = useState(initial.signal);
  const [lowScore, setLowScore] = useState(initial.lowScore);
  const [hitSessions, setHitSessions] = useState<ReadonlySet<string> | null>(null);
  const [fresh, setFresh] = useState<ReadonlySet<string>>(EMPTY_SET);
  const [selectedIdx, setSelectedIdx] = useState(snapshot?.selectedIdx ?? 0);
  const [loading, setLoading] = useState(snapshot === null);
  const [loadingMore, setLoadingMore] = useState(false);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [offline, setOffline] = useState(false);
  const searchRef = useRef<HTMLInputElement>(null);
  const tableRef = useRef<HTMLDivElement>(null);
  const pending = useRef<AbortController | null>(null);
  const skipFirstLoad = useRef(snapshot !== null);

  const filterParams = useMemo(
    () =>
      filtersToParams({ query, harness, actor, repo, onlyErrors, onlySubAgents, signal, lowScore }),
    [query, harness, actor, repo, onlyErrors, onlySubAgents, signal, lowScore],
  );
  const qs = filterParams.toString();
  const hasFilters = qs !== "";

  const load = useCallback(
    async (offset = 0, quiet = false) => {
      pending.current?.abort();
      const request = new AbortController();
      pending.current = request;
      const more = offset > 0;
      setLoading(!more && !quiet);
      setLoadingMore(more);
      if (!quiet) setError(null);
      try {
        const f = filtersFromSearch(qs);
        const kind = kindShown(f);
        const list = fetchSessions(
          {
            kind,
            query: f.query,
            harness: f.harness,
            actor: f.actor,
            repo: f.repo,
            signal: f.signal,
            hasError: f.onlyErrors,
            limit: SESSIONS_PER_PAGE + 1,
            offset,
          },
          request.signal,
        );
        const counting = more ? null : fetchSessionCounts(f.query, request.signal);
        counting?.catch(() => undefined);
        const page = await list;
        if (request.signal.aborted) return;
        const rows = page.slice(0, SESSIONS_PER_PAGE);
        const pageHasMore = page.length > SESSIONS_PER_PAGE;
        const append = (prev: ReadonlyArray<ListedSession>) => {
          if (!more) return rows;
          const seen = new Set(prev.map((s) => s.session_uid));
          return [...prev, ...rows.filter((s) => !seen.has(s.session_uid))];
        };
        setSessions(append);
        setCounts((known) => (known?.query === f.query ? { ...known, kind } : known));
        setHasMore(pageHasMore);
        setNextOffset(offset + rows.length);
        if (!more) {
          setSelectedIdx(0);
          setUnfolded(new Map());
          onRefreshed();
        }
        setLoading(false);
        const fresh = await counting;
        if (request.signal.aborted) return;
        if (fresh) setCounts({ ...fresh, kind, query: f.query });
        setError(null);
        setOffline(false);
      } catch (err) {
        if (request.signal.aborted || isAbort(err)) return;
        setError(errorText(err, "Failed to load sessions."));
        setOffline(isUnreachable(err));
      } finally {
        if (pending.current === request) {
          setLoading(false);
          setLoadingMore(false);
        }
      }
    },
    [qs, onRefreshed],
  );

  const loadMore = useCallback(() => {
    if (hasMore && !loading && !loadingMore) void load(nextOffset);
  }, [hasMore, loading, loadingMore, load, nextOffset]);

  const reconnect = useCallback(() => void load(0, true), [load]);
  useReconnect(offline, setOffline, reconnect);

  const latestQs = useRef(qs);
  const known = useRef(sessions);
  const keepSelected = useRef<string | null>(null);
  const selectedKey = useRef<string | null>(null);
  useLayoutEffect(() => {
    latestQs.current = qs;
    known.current = sessions;
  });

  // why: a full reload would move the selection and close the sub-agents somebody has open
  const mergeNewest = useCallback(async () => {
    if (pending.current && !pending.current.signal.aborted && known.current.length === 0) return;
    const f = filtersFromSearch(qs);
    try {
      const page = await fetchSessions({
        kind: kindShown(f),
        query: f.query,
        harness: f.harness,
        actor: f.actor,
        repo: f.repo,
        signal: f.signal,
        hasError: f.onlyErrors,
        limit: SESSIONS_PER_PAGE,
      });
      if (latestQs.current !== qs) return;
      const before = new Set(known.current.map((s) => s.session_uid));
      const arrived = page.filter((s) => !before.has(s.session_uid)).map((s) => s.session_uid);
      const newest = new Set(page.map((s) => s.session_uid));
      keepSelected.current = selectedKey.current;
      setSessions((prev) => [...page, ...prev.filter((s) => !newest.has(s.session_uid))]);
      if (arrived.length > 0) {
        setFresh(new Set(arrived));
        window.setTimeout(() => setFresh(EMPTY_SET), 2600);
      }
    } catch {
      // why: the live tail only adds to a list that already loaded, so a missed refresh is not an error to show
    }
  }, [qs]);

  useEffect(() => {
    let timer = 0;
    const off = live.subscribe(() => {
      if (timer !== 0) return;
      timer = window.setTimeout(() => {
        timer = 0;
        void mergeNewest();
      }, 800);
    });
    return () => {
      off();
      window.clearTimeout(timer);
    };
  }, [live, mergeNewest]);

  const signalsKnown = signalRules !== null;
  useEffect(() => {
    setHitSessions(null);
    if (!signal || !signalsKnown) return;
    const request = new AbortController();
    fetchSignalHits({ signal, limit: 500 }, request.signal)
      .then((hits) => setHitSessions(new Set(hits.map((hit) => hit.session_uid))))
      .catch(() => undefined);
    return () => request.abort();
  }, [signal, signalsKnown]);

  useEffect(() => {
    if (skipFirstLoad.current) {
      skipFirstLoad.current = false;
      return;
    }
    const search = qs ? `?${qs}` : "";
    if (window.location.pathname === "/sessions" && window.location.search !== search) {
      window.history.replaceState({}, "", `/sessions${search}`);
    }
    // Discard the old filter's rows and pagination before the new request can fail.
    setSessions([]);
    setHasMore(false);
    setNextOffset(0);
    setUnfolded(new Map());
    setSelectedIdx(0);
    void load();
  }, [load, qs]);

  const waitsForFirst = !hasFilters && !loading && !error && sessions.length === 0;
  useEffect(() => {
    if (!waitsForFirst) return;
    const timer = window.setTimeout(() => void load(0, true), RECONNECT_MS);
    return () => window.clearTimeout(timer);
  }, [waitsForFirst, sessions, load]);

  useEffect(() => () => pending.current?.abort(), []);

  useLayoutEffect(() => {
    if (snapshot) window.scrollTo(0, snapshot.scrollY);
  }, [snapshot]);

  const openRow = (uid: string, idx: number) => {
    onLeave({
      search: window.location.search,
      sessions,
      unfolded,
      counts,
      nextOffset,
      hasMore,
      selectedIdx: idx,
      scrollY: window.scrollY,
    });
    onOpen(uid);
  };

  // why: a server that filters by signal itself may send no badges, and then every row it sent already matches
  const shownSessions = useMemo(() => {
    const canTell = hitSessions !== null || sessions.some((s) => s.signals !== undefined);
    const bySignal = signal && canTell ? filterBySignal(sessions, signal, hitSessions ?? undefined) : sessions;
    return lowScore ? filterByLowScore(bySignal) : bySignal;
  }, [sessions, signal, hitSessions, lowScore]);

  const rows = useMemo(
    () =>
      shownSessions.flatMap((session): ReadonlyArray<SessionRow> => {
        const uid = session.session_uid;
        const top = { key: uid, session, depth: 0 };
        const below = unfolded.get(uid);
        return below ? [top, ...inFamilyOrder(uid, below)] : [top];
      }),
    [shownSessions, unfolded],
  );

  useLayoutEffect(() => {
    const key = keepSelected.current;
    keepSelected.current = null;
    const at = key === null ? -1 : rows.findIndex((row) => row.key === key);
    if (at >= 0 && at !== selectedIdx) setSelectedIdx(at);
    selectedKey.current = rows[at >= 0 ? at : selectedIdx]?.key ?? null;
  }, [rows, selectedIdx]);

  const wide = signalsKnown || sessions.some(hasObservability);
  const signalList = useMemo(() => {
    const facets = signalFacets(signalRules, sessions);
    return signal && !facets.some((facet) => facet.name === signal)
      ? [...facets, { name: signal, severity: "", count: -1, window: "shown" as const }]
      : facets;
  }, [signalRules, sessions, signal]);
  const lowScoreCount = useMemo(() => filterByLowScore(sessions).length, [sessions]);
  const hasScores = lowScore || sessions.some((s) => isNumber(s.avg_score));

  const fold = (uid: string, idx: number, open: boolean) => {
    setSelectedIdx(idx);
    if (!open) {
      setUnfolded((known) => new Map([...known].filter(([key]) => key !== uid)));
      return;
    }
    if (unfolded.has(uid)) return;
    void fetchFamily(uid)
      .then((family) => {
        setError(null);
        setUnfolded((known) => new Map([...known, [uid, family.sub_agents]]));
        setSelectedIdx((at) => (at > idx ? at + family.sub_agents.length : at));
      })
      .catch((err) => setError(errorText(err, "Failed to load the sub-agents.")));
  };

  const foldSelected = (open: boolean) => {
    let idx = selectedIdx;
    while (idx > 0 && (rows[idx]?.depth ?? 0) > 0) idx -= 1;
    const top = rows[idx]?.session;
    if (!top || top.sub_agents === 0) return;
    if (!open) moveSelection(idx);
    fold(top.session_uid, idx, open);
  };

  const rowActions = useRef<RowActions>({ open: openRow, fold });
  useLayoutEffect(() => {
    rowActions.current = { open: openRow, fold };
  });

  const moveSelection = (idx: number) => {
    dropButtonFocus();
    setSelectedIdx(idx);
    tableRef.current
      ?.querySelectorAll("tbody tr")
      [idx]?.scrollIntoView({ block: "nearest", inline: "nearest" });
  };

  useEffect(() => {
    const onKey = (ev: KeyboardEvent) => {
      if (isShortcutChord(ev)) return;
      const activeTag = document.activeElement?.tagName;
      if (activeTag === "INPUT" || activeTag === "SELECT" || activeTag === "TEXTAREA") {
        if (ev.key === "Escape") {
          (document.activeElement as HTMLElement).blur();
        }
        return;
      }
      if (ev.key === "/") {
        ev.preventDefault();
        searchRef.current?.focus();
      } else if (ev.key === "j") {
        if (selectedIdx >= rows.length - 1) loadMore();
        moveSelection(Math.min(selectedIdx + 1, Math.max(rows.length - 1, 0)));
      } else if (ev.key === "k") {
        moveSelection(Math.max(selectedIdx - 1, 0));
      } else if (ev.key === "ArrowRight" || ev.key === "ArrowLeft") {
        foldSelected(ev.key === "ArrowRight");
      } else if (ev.key === "e") {
        setOnlyErrors((v) => !v);
      } else if (ev.key === "r") {
        void load();
      } else if (ev.key === "Enter" && !loading && !focusTakesEnter()) {
        const chosen = rows[selectedIdx];
        if (chosen) openRow(chosen.session.session_uid, selectedIdx);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  const facets = useMemo(() => countsOf(counts), [counts]);
  const subAgents = counts?.sub_agents.total ?? 0;
  const hasSubAgents = (counts?.sub_agents.by_harness.length ?? 0) > 0;

  const exportHref = (fmt: string) => `/v1/export?format=${fmt}${qs ? `&${qs}` : ""}`;
  const onlyKind = !filtersToParams({
    query,
    harness,
    actor,
    repo,
    onlyErrors,
    onlySubAgents: false,
    signal,
    lowScore,
  }).toString();
  const shownTotal = hasMore && onlyKind && counts ? ` of ${facets.total.toLocaleString()}` : "";
  const narrowedHere = shownSessions.length !== sessions.length;

  return (
    <div className="sessions-layout">
      <aside className="facet-rail" aria-label="Session filters">
        <div>
          <div className="facet-group-title">Origin Developer</div>
          <button
            type="button"
            className="facet-btn"
            aria-pressed={actor === ""}
            onClick={() => setActor("")}
          >
            <span className="facet-label">All developers</span>
            <span className="facet-count">
              {counts ? facets.total.toLocaleString() : ""}
            </span>
          </button>
          {facets.by_actor.map(([handle, count]) => {
            const dev = collectors?.developers.get(handle);
            return (
              <button
                key={handle}
                type="button"
                className="facet-btn"
                title={dev?.facet}
                aria-pressed={actor === handle}
                onClick={() => setActor((cur) => (cur === handle ? "" : handle))}
              >
                <span className="facet-label mono">
                  {dev ? <span className="collector-dot" data-state={dev.state} aria-hidden="true" /> : null}
                  @{handle}
                </span>
                <span className="facet-count">{count.toLocaleString()}</span>
              </button>
            );
          })}
        </div>

        <div>
          <div className="facet-group-title">Harness</div>
          {facets.by_harness.map(([h, count]) => (
            <button
              key={h}
              type="button"
              className="facet-btn"
              aria-pressed={harness === h}
              onClick={() => setHarness((cur) => (cur === h ? "" : h))}
            >
              <span className="facet-label mono">{h}</span>
              <span className="facet-count">{count.toLocaleString()}</span>
            </button>
          ))}
        </div>

        {signalList.length > 0 ? (
          <div>
            <div className="facet-group-title">Signals</div>
            {signalList.map((facet) => (
              <button
                key={facet.name}
                type="button"
                className="facet-btn"
                aria-pressed={signal === facet.name}
                title={
                  facet.window === "24h"
                    ? `${facet.name}: ${facet.count} hits in the last 24 hours`
                    : `${facet.name}: on ${Math.max(facet.count, 0)} of the sessions shown`
                }
                onClick={() => setSignal((cur) => (cur === facet.name ? "" : facet.name))}
              >
                <span className="facet-label mono">{facet.name}</span>
                <span
                  className={
                    facet.count > 0
                      ? `facet-count facet-count-${severityTone(facet.severity)}`
                      : "facet-count"
                  }
                >
                  {facet.count >= 0 ? facet.count.toLocaleString() : ""}
                </span>
              </button>
            ))}
          </div>
        ) : null}

        {hasScores ? (
          <div>
            <div className="facet-group-title">Eval Score</div>
            <button
              type="button"
              className="facet-btn"
              aria-pressed={lowScore}
              title="Traces whose average score is below 0.70, among the sessions loaded"
              onClick={() => setLowScore((v) => !v)}
            >
              <span className="facet-label">Score &lt; {LOW_SCORE_BELOW.toFixed(2)}</span>
              <span className={lowScoreCount > 0 ? "facet-count facet-count-danger" : "facet-count"}>
                {lowScoreCount.toLocaleString()}
              </span>
            </button>
          </div>
        ) : null}

        <div>
          <div className="facet-group-title">Status</div>
          <button
            type="button"
            className="facet-btn"
            aria-pressed={onlyErrors}
            onClick={() => setOnlyErrors((v) => !v)}
          >
            <span className="facet-label">Has tool errors</span>
            <span className="facet-count">
              {counts ? facets.with_errors.toLocaleString() : ""}
            </span>
          </button>
          {hasSubAgents || onlySubAgents ? (
            <button
              type="button"
              className="facet-btn"
              aria-pressed={onlySubAgents}
              onClick={() => setOnlySubAgents((v) => !v)}
            >
              <span className="facet-label">Sub-agents</span>
              <span className="facet-count">{counts ? subAgents.toLocaleString() : ""}</span>
            </button>
          ) : null}
        </div>

        {facets.by_repo.length > 0 ? (
          <div>
            <div className="facet-group-title">Repositories</div>
            {facets.by_repo.map(([slug, count]) => (
              <button
                key={slug}
                type="button"
                className="facet-btn"
                aria-pressed={repo === slug}
                onClick={() => setRepo((cur) => (cur === slug ? "" : slug))}
                title={slug}
              >
                <span className="facet-label mono">{shortRepo(slug)}</span>
                <span className="facet-count">{count.toLocaleString()}</span>
              </button>
            ))}
          </div>
        ) : null}

        <div className="facet-rail-foot" aria-hidden="true">
          <span>CLIENT-REDACTED VAULT</span>
        </div>
      </aside>

      <section className="sessions-main">
        <div className="bar-strip">
          <div className="bar-group">
            <input
              ref={searchRef}
              className="input input-wide"
              placeholder="Search traces, tool errors, files (press /)..."
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              aria-label="Search traces"
            />
            <button
              type="button"
              className={onlyErrors ? "btn btn-danger" : "btn"}
              aria-pressed={onlyErrors}
              onClick={() => setOnlyErrors((v) => !v)}
            >
              Errors only
            </button>
            {signal ? (
              <button
                type="button"
                className="btn btn-active"
                title="Stop filtering by this signal"
                onClick={() => setSignal("")}
              >
                signal:{signal} ×
              </button>
            ) : null}
            {hasFilters ? (
              <button
                type="button"
                className="btn"
                onClick={() => {
                  setQuery("");
                  setActor("");
                  setRepo("");
                  setHarness("");
                  setOnlyErrors(false);
                  setOnlySubAgents(false);
                  setSignal("");
                  setLowScore(false);
                }}
              >
                Clear
              </button>
            ) : null}
            <button type="button" className="btn" onClick={() => void load()}>
              Refresh
            </button>
          </div>

          <div className="bar-group">
            <ExportLink href={exportHref("parquet")} onProblem={onProblem}>
              Parquet
            </ExportLink>
            <ExportLink href={exportHref("jsonl")} onProblem={onProblem}>
              JSONL
            </ExportLink>
            <ExportLink href={exportHref("eval-cases")} onProblem={onProblem}>
              Eval cases
            </ExportLink>
            <ExportLink href={exportHref("raw-bundle")} onProblem={onProblem}>
              Raw zstd
            </ExportLink>
          </div>
        </div>

        <ErrorAlert error={error} />

        <div className="table-wrap" ref={tableRef}>
          {loading ? (
            <div className="empty-state">Loading archived sessions...</div>
          ) : sessions.length === 0 && error ? null : shownSessions.length === 0 ? (
            <div className="empty-state">
              {sessions.length > 0 ? (
                <>
                  None of the {sessions.length.toLocaleString()} sessions loaded match
                  {signal ? ` signal:${signal}` : ""}
                  {lowScore ? ` score < ${LOW_SCORE_BELOW.toFixed(2)}` : ""}.
                  {hasMore ? " Load more below to look further back." : ""}
                </>
              ) : hasFilters ? (
                "No matching sessions."
              ) : (
                <>
                  No sessions yet. If <code>tapekeep up</code> is running, the first ones appear
                  here in a few seconds.
                </>
              )}
            </div>
          ) : (
            <table className={wide ? "dense-table dense-table-wide" : "dense-table"}>
              <colgroup>
                <col className="col-session" />
                <col className="col-dev" />
                <col className="col-harness" />
                <col className="col-repo" />
                {wide ? (
                  <>
                    <col className="col-signals" />
                    <col className="col-score" />
                    <col className="col-duration" />
                  </>
                ) : null}
                <col className="col-ev" />
                <col className="col-cache" />
                <col className="col-err" />
                <col className="col-age" />
              </colgroup>
              <thead>
                <tr>
                  <th><ColHelp label={wide ? "Trace / Title" : "Session"} tip="Trace title and related sub-agents. Open a row to inspect its events." /></th>
                  <th><ColHelp label="Dev" tip="Developer who uploaded the trace. Click a handle to filter by developer." /></th>
                  <th><ColHelp label={wide ? "Source" : "Harness"} tip="Harness or SDK that produced this trace." /></th>
                  <th><ColHelp label="Repo" tip="Repository where the session ran, when available." /></th>
                  {wide ? (
                    <>
                      <th><ColHelp label="Signals" tip="Rules that matched this trace. Click a badge to filter by rule." /></th>
                      <th><ColHelp label="Score" tip="Average of the scores recorded for this trace." /></th>
                      <th className="num-cell"><ColHelp label="Duration" tip="Total wall-clock time from first to last event in the trace. Click a row to inspect per-step span latency and TTFT." /></th>
                    </>
                  ) : null}
                  <th className="num-cell"><ColHelp label="Ev" tip="Number of events recorded in this trace." /></th>
                  <th><ColHelp label={wide ? "Cache / Cost" : "Cache"} tip="Share of input tokens read from cache. Trace cost is in US dollars when available. A tilde marks an estimate." /></th>
                  <th className="num-cell"><ColHelp label="Err" tip="Number of tool errors in this trace." /></th>
                  <th className="num-cell"><ColHelp label="Age" tip="Time since the last event in the trace." /></th>
                </tr>
              </thead>
              <tbody>
                {rows.map(({ key, session, depth }, idx) => (
                  <SessionListRow
                    key={key}
                    session={session}
                    depth={depth}
                    idx={idx}
                    selected={idx === selectedIdx}
                    unfolded={unfolded.has(session.session_uid)}
                    wide={wide}
                    fresh={fresh.has(session.session_uid)}
                    actions={rowActions}
                    onActor={setActor}
                    onSignal={setSignal}
                  />
                ))}
              </tbody>
            </table>
          )}
        </div>

        <div className="sess-foot">
          <span>
            j/k select   Enter open waterfall   / search   e errors only
            {sessions.some((s) => s.sub_agents > 0) ? "   ←/→ sub-agents" : ""}
          </span>
          <span>
            {narrowedHere
              ? `${shownSessions.length.toLocaleString()} of ${sessions.length.toLocaleString()} loaded`
              : `${sessions.length.toLocaleString()}${shownTotal}`}{" "}
            session{sessions.length === 1 ? "" : "s"} {narrowedHere ? "match" : "shown"}
            {hasMore ? (
              <>
                {"  "}
                <button type="button" className="dev-link" onClick={loadMore}>
                  {loadingMore ? "Loading..." : "Load more"}
                </button>
              </>
            ) : null}
          </span>
        </div>
      </section>
    </div>
  );
}

interface FamilyLink {
  readonly what: "sub-agent" | "main chat" | "parent";
  readonly uid: string;
  readonly name: string;
}

interface Promotion {
  readonly eventUid: string | null;
  readonly title: string;
  readonly what: string;
}

function averageScore(scores: ReadonlyArray<ScoreRecord>): number | null {
  const values = scores.map((score) => score.value_num).filter(isNumber);
  return values.length > 0 ? values.reduce((sum, v) => sum + v, 0) / values.length : null;
}

function SessionDetailView({
  signalRules,
  uid,
  onOpen,
  onBack,
  onProblem,
  live,
  showToast,
  onDatasetsChanged,
}: {
  readonly uid: string;
  readonly onOpen: (uid: string) => void;
  readonly onBack: () => void;
  readonly onProblem: (message: AlertMessage | null) => void;
  readonly live: LiveFeed;
  readonly showToast: ShowToast;
  readonly signalRules: readonly SignalRule[] | null;
  readonly onDatasetsChanged: () => void;
}) {
  const [detail, setDetail] = useState<SessionDetail | null>(null);
  const [family, setFamily] = useState<SessionFamily | null>(null);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [offline, setOffline] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const [copiedMd, setCopiedMd] = useState(false);
  const [copiedSpan, setCopiedSpan] = useState(false);

  const [spanFilter, setSpanFilter] = useState<SpanFilter>("all");
  const [spanSearch, setSpanSearch] = useState("");
  const [zoom, setZoom] = useState<ZoomLevel>(1);
  const [denseRows, setDenseRows] = useState(false);
  const [compactLabels, setCompactLabels] = useState(false);
  const [fullScreen, setFullScreen] = useState(false);
  const [showFiles, setShowFiles] = useState(false);
  const [inspectedUid, setInspectedUid] = useState<string | null>(null);
  const [hoveredSpan, setHoveredSpan] = useState<ComputedSpan | null>(null);
  const [activeIdx, setActiveIdx] = useState(0);
  const [folded, setFolded] = useState<ReadonlySet<string>>(EMPTY_SET);
  const [hits, setHits] = useState<readonly SignalHit[]>([]);
  const [hitError, setHitError] = useState<AlertMessage | null>(null);
  const [hitTick, setHitTick] = useState(0);
  useEffect(() => {
    const request = new AbortController();
    fetchSignalHits({ session: uid, limit: 500 }, request.signal)
      .then((list) => {
        setHits(list);
        setHitError(null);
      })
      .catch((err) => {
        if (!request.signal.aborted && !isUnsupported(err)) {
          setHitError(errorText(err, "Could not load signal findings."));
        }
      });
    return () => request.abort();
  }, [uid, attempt, hitTick]);
  const { findings, byEvent } = useMemo(
    () => traceFindings(hits, signalRules ?? [], detail?.events ?? []),
    [hits, signalRules, detail],
  );
  const [scores, setScores] = useState<ReadonlyArray<ScoreRecord>>([]);
  const [scoresError, setScoresError] = useState<AlertMessage | null>(null);
  const [scoresOff, setScoresOff] = useState(false);
  const [scoreTick, setScoreTick] = useState(0);
  const [showScores, setShowScores] = useState(false);
  const [promotion, setPromotion] = useState<Promotion | null>(null);
  const [stale, setStale] = useState(false);

  const [scrollTop, setScrollTop] = useState(0);
  const [viewportH, setViewportH] = useState(640);
  const scrollRef = useRef<HTMLDivElement>(null);

  const reconnect = useCallback(() => setAttempt((n) => n + 1), []);
  useReconnect(offline, setOffline, reconnect);

  useEffect(() => {
    let active = true;
    setInspectedUid(null);
    setHoveredSpan(null);
    setActiveIdx(0);
    const load = async () => {
      try {
        const d = await fetchSessionDetail(uid);
        if (!active) return;
        setError(null);
        setOffline(false);
        setDetail(d);
        setStale(false);
        const rows = d.events.filter((ev) => !isEmptyRecord(ev)).length;
        if (rows > 400) {
          setZoom(8);
          setDenseRows(true);
        } else if (rows > 100) {
          setZoom(4);
        } else {
          setZoom(1);
          setDenseRows(false);
        }
      } catch (err) {
        if (!active) return;
        setError(errorText(err, "Failed to load session."));
        setOffline(isUnreachable(err));
        return;
      }
      try {
        const f = await fetchFamily(uid);
        if (active) setFamily(f);
      } catch (err) {
        if (!active) return;
        if (isUnreachable(err)) setOffline(true);
        else onProblem(errorText(err, "Failed to load the sub-agents."));
      }
    };
    void load();
    return () => {
      active = false;
    };
  }, [uid, attempt, onProblem]);

  useEffect(() => {
    const request = new AbortController();
    fetchSessionScores(uid, request.signal)
      .then((list) => {
        setScores(list);
        setScoresOff(false);
        setScoresError(null);
      })
      .catch((err) => {
        // why: the trace itself loaded, so a missing scores API only switches the scoring controls off
        if (request.signal.aborted) return;
        if (isUnsupported(err)) setScoresOff(true);
        else setScoresError(errorText(err, "Could not load scores."));
      });
    return () => request.abort();
  }, [uid, attempt, scoreTick]);

  useEffect(
    () =>
      live.subscribe((event) => {
        if (event.type === "signal_hit" && event.data.session_uid === uid) setHitTick((n) => n + 1);
        if (event.type === "score_created" && event.data.session_uid === uid) {
          setScoreTick((n) => n + 1);
        } else if (event.type === "trace_ingested" && event.data.session_uid === uid) {
          setStale(true);
        }
      }),
    [live, uid],
  );

  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    // Findings and score controls can resize the virtualized viewport after the trace renders.
    const syncSize = () => setViewportH(el.clientHeight || 640);
    syncSize();
    const observer = new ResizeObserver(syncSize);
    observer.observe(el);
    return () => observer.disconnect();
  }, [fullScreen, detail]);

  const { spans: allSpans, totalMs, nested } = useMemo(
    () => buildWaterfallSpans(detail?.events ?? []),
    [detail],
  );

  const [shownSpans, emptySpans] = useMemo(() => {
    const shown: ComputedSpan[] = [];
    const empty: ComputedSpan[] = [];
    for (const s of allSpans) (isEmptyRecord(s.event) ? empty : shown).push(s);
    return [shown, empty];
  }, [allSpans]);

  const familyLinks = useMemo(() => {
    const links = new Map<string, FamilyLink>();
    for (const s of family?.sub_agents ?? []) {
      if (!s.started_by_event) continue;
      links.set(s.started_by_event, { what: "sub-agent", uid: s.session_uid, name: nameOf(s) });
    }
    const parent = family?.parents[family.parents.length - 1];
    const task = shownSpans.find((s) => s.kindTone === "user") ?? shownSpans[0];
    if (parent && task) {
      const what = parent.sub_agent ? "parent" : "main chat";
      links.set(task.event.event_uid, { what, uid: parent.session_uid, name: parent.title });
    }
    return links;
  }, [family, shownSpans]);

  const counts = useMemo(() => {
    let tools = 0;
    let errors = 0;
    let redacted = 0;
    let redactionTotal = 0;
    for (const s of allSpans) {
      if (s.event.redaction_count > 0) {
        redacted += 1;
        redactionTotal += s.event.redaction_count;
      }
    }
    for (const s of shownSpans) {
      if (s.kindTone === "tool" || s.event.tool_name) tools += 1;
      if (s.kindTone === "err") errors += 1;
    }
    return {
      total: shownSpans.length,
      tools,
      errors,
      redacted,
      redactionTotal,
      empty: emptySpans.length,
    };
  }, [allSpans, shownSpans, emptySpans]);

  const unfoldedSpans = useMemo(() => {
    const needle = spanSearch.trim().toLowerCase();
    const rest = spanFilter === "redacted" || spanFilter === "flagged" ? allSpans : shownSpans;
    const from = spanFilter === "empty" ? emptySpans : rest;
    return from.filter((s) => {
      if (spanFilter === "flagged" && !byEvent.has(s.event.event_uid)) return false;
      if (spanFilter === "tools" && !(s.kindTone === "tool" || s.event.tool_name)) return false;
      if (spanFilter === "errors" && s.kindTone !== "err") return false;
      if (spanFilter === "redacted" && s.event.redaction_count <= 0) return false;
      if (needle) {
        const hay = `${s.kindLabel} ${s.summary} ${s.event.text_body}`.toLowerCase();
        if (!hay.includes(needle)) return false;
      }
      return true;
    });
  }, [allSpans, shownSpans, emptySpans, spanFilter, spanSearch, byEvent]);

  // why: a filter or a search has to find spans inside a folded parent too, so folding only applies to the whole tree
  const canFold = nested && spanFilter === "all" && spanSearch.trim() === "";
  const { rows: filteredSpans, hidden: hiddenUnder } = useMemo(
    () => foldSpans(unfoldedSpans, canFold ? folded : EMPTY_SET),
    [unfoldedSpans, canFold, folded],
  );

  const parents = useMemo(
    () => allSpans.filter((s) => s.hasChildren).map((s) => s.event.event_uid),
    [allSpans],
  );
  const hasTtft = useMemo(() => allSpans.some((s) => s.ttftUnit !== null), [allSpans]);

  const scoreOfSpan = useMemo(() => {
    const byEvent = new Map<string, ScoreRecord[]>();
    for (const score of scores) {
      if (!score.event_uid) continue;
      byEvent.set(score.event_uid, [...(byEvent.get(score.event_uid) ?? []), score]);
    }
    return byEvent;
  }, [scores]);
  const traceScores = useMemo(() => scores.filter((score) => !score.event_uid), [scores]);

  const inspectedIdx = useMemo(
    () =>
      inspectedUid
        ? filteredSpans.findIndex((s) => s.event.event_uid === inspectedUid)
        : -1,
    [filteredSpans, inspectedUid],
  );

  const inspectedSpan = inspectedIdx >= 0 ? filteredSpans[inspectedIdx] ?? null : null;

  const inspectedEvent = inspectedSpan?.event;
  const detailHarness = detail?.session.harness ?? "";
  const inspectedText = useMemo(
    () => (inspectedEvent ? wholeText(inspectedEvent, detailHarness) : ""),
    [inspectedEvent, detailHarness],
  );

  const inspectedLink = inspectedUid ? familyLinks.get(inspectedUid) : undefined;

  const minimapSlots = useMemo(
    () => buildMinimapSlots(filteredSpans, inspectedUid, byEvent),
    [filteredSpans, inspectedUid, byEvent],
  );

  const rowHeight = denseRows ? 23 : 30;

  const scrollToSpan = useCallback(
    (span: ComputedSpan, visiblePos: number) => {
      const el = scrollRef.current;
      if (!el) return;
      const targetTop = Math.max(0, visiblePos * rowHeight - el.clientHeight * 0.35);
      const trackScrollable = Math.max(0, el.scrollWidth - el.clientWidth);
      const targetLeft =
        trackScrollable > 0
          ? Math.max(0, (span.startUnit / 1000) * trackScrollable - el.clientWidth * 0.15)
          : 0;
      el.scrollTo({ top: targetTop, left: targetLeft, behavior: "smooth" });
    },
    [rowHeight],
  );

  const openSpan = useCallback(
    (span: ComputedSpan, visiblePos: number, alsoScroll = false) => {
      setActiveIdx(visiblePos);
      setInspectedUid(span.event.event_uid);
      setCopiedSpan(false);
      if (alsoScroll) {
        scrollToSpan(span, visiblePos);
      }
    },
    [scrollToSpan],
  );

  const onlyFlagged = () => {
    setSpanFilter("flagged");
    setSpanSearch("");
    setActiveIdx(0);
    scrollRef.current?.scrollTo(0, 0);
  };
  const jumpToFinding = (id: string) => {
    const pos = shownSpans.findIndex((s) => s.event.event_uid === id);
    const list = pos < 0 ? emptySpans : shownSpans;
    const idx = pos < 0 ? list.findIndex((s) => s.event.event_uid === id) : pos;
    const span = list[idx];
    if (!span) return;
    setSpanSearch("");
    setFolded(EMPTY_SET);
    setSpanFilter(pos < 0 ? "empty" : "all");
    openSpan(span, idx);
    window.requestAnimationFrame(() => scrollToSpan(span, idx));
  };

  const jumpNextError = useCallback(() => {
    // why: the next error may sit inside a folded parent, so the search runs over the open tree and unfolds it
    const list = unfoldedSpans;
    if (list.length === 0) return;
    const at = filteredSpans[activeIdx];
    const start = (at ? list.indexOf(at) : -1) + 1;
    for (let offset = 0; offset < list.length; offset += 1) {
      const idx = (start + offset) % list.length;
      const cand = list[idx]!;
      if (cand.kindTone === "err") {
        setFolded(EMPTY_SET);
        openSpan(cand, idx, true);
        return;
      }
    }
  }, [unfoldedSpans, filteredSpans, activeIdx, openSpan]);

  const toggleFold = useCallback((eventUid: string) => {
    setFolded((cur) => {
      const next = new Set(cur);
      if (!next.delete(eventUid)) next.add(eventUid);
      return next;
    });
  }, []);

  useEffect(() => {
    const onKey = (ev: KeyboardEvent) => {
      if (isShortcutChord(ev)) return;
      const tag = document.activeElement?.tagName;
      if (tag === "INPUT" || tag === "SELECT" || tag === "TEXTAREA") {
        if (ev.key === "Escape") (document.activeElement as HTMLElement).blur();
        return;
      }
      if (ev.key === "Escape") {
        if (inspectedUid) {
          setInspectedUid(null);
        } else if (fullScreen) {
          setFullScreen(false);
        }
      } else if (ev.key === "f") {
        ev.preventDefault();
        setFullScreen((v) => !v);
      } else if (ev.key === "e") {
        ev.preventDefault();
        jumpNextError();
      } else if (ev.key === "j" && filteredSpans.length > 0) {
        dropButtonFocus();
        const next = Math.min(activeIdx + 1, filteredSpans.length - 1);
        const span = filteredSpans[next]!;
        setActiveIdx(next);
        if (inspectedUid) setInspectedUid(span.event.event_uid);
        scrollToSpan(span, next);
      } else if (ev.key === "k" && filteredSpans.length > 0) {
        dropButtonFocus();
        const prev = Math.max(activeIdx - 1, 0);
        const span = filteredSpans[prev]!;
        setActiveIdx(prev);
        if (inspectedUid) setInspectedUid(span.event.event_uid);
        scrollToSpan(span, prev);
      } else if (ev.key === "Enter" && filteredSpans.length > 0 && !focusTakesEnter()) {
        const span = filteredSpans[activeIdx];
        if (span) openSpan(span, activeIdx, false);
      } else if (ev.key === "+" || ev.key === "=") {
        const i = ZOOM_LEVELS.indexOf(zoom);
        if (i < ZOOM_LEVELS.length - 1) setZoom(ZOOM_LEVELS[i + 1]!);
      } else if (ev.key === "-") {
        const i = ZOOM_LEVELS.indexOf(zoom);
        if (i > 0) setZoom(ZOOM_LEVELS[i - 1]!);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [inspectedUid, fullScreen, filteredSpans, activeIdx, zoom, jumpNextError, openSpan, scrollToSpan]);

  if (error) {
    return (
      <div className="shell">
        <button type="button" className="btn" onClick={onBack}>
          Sessions
        </button>
        <ErrorAlert error={error} className="mt-md" />
      </div>
    );
  }

  if (!detail) {
    return (
      <div className="shell">
        <div className="empty-state">Loading trace waterfall...</div>
      </div>
    );
  }

  const { session, events, files_touched } = detail;
  const sessionSignals = sortedBadges(session.signals);
  const avgScore = isNumber(session.avg_score) ? session.avg_score : averageScore(scores);
  const showCostCell = isNumber(session.cost_usd) || avgScore !== null || !scoresOff;
  const sessionName = session.title || session.external_session_id;
  const inspectedScores = inspectedSpan ? (scoreOfSpan.get(inspectedSpan.event.event_uid) ?? []) : [];
  const inspectedParent =
    inspectedSpan && canFold && inspectedSpan.depth > 0
      ? filteredSpans.slice(0, inspectedIdx).reverse().find((s) => s.depth < inspectedSpan.depth)
      : undefined;

  const onScoreCreated = (score: ScoreRecord) => {
    setScores((known) => [score, ...known.filter((s) => s.score_uid !== score.score_uid)]);
    showToast(
      `Recorded ${score.name} ${formatScore(score.value_num)} on ${score.event_uid ? "span" : "trace"} ${shortUid(score.event_uid ?? score.session_uid)}`,
      {
        label: "Undo",
        run: () => {
          showToast("Removing score…");
          void deleteScore(score.score_uid).then(() => {
            onScoreDeleted(score.score_uid);
            showToast("Score removed");
          }).catch(err => {
            const error = errorText(err, "Could not undo the score.");
            showToast(typeof error === "string" ? error : error.message);
            setScoresError(error);
          });
        },
      },
    );
  };
  const onScoreDeleted = (scoreUid: string) => {
    setScores((known) => known.filter((s) => s.score_uid !== scoreUid));
  };

  const copyMarkdown = async () => {
    const lines = [
      `# ${session.title || session.external_session_id}`,
      `- Origin dev: @${session.actor_handle}`,
      `- Visibility: ${session.visibility}`,
      `- Harness: ${session.harness}`,
      `- Repo: ${session.repo_slug ?? "-"}`,
      `- Model: ${session.primary_model ?? "-"}`,
      ...(counts.empty > 0 ? [`- ${emptyRecordsHidden(counts.empty)}`] : []),
      "",
      ...events
        .filter((ev) => !isEmptyRecord(ev))
        .map(
          (ev) => `### #${ev.seq_num} ${ev.role ?? ev.event_kind} (${ev.occurred_at})\n\n${wholeText(ev, session.harness)}\n`,
        ),
    ];
    const ok = await copyTextToClipboard(lines.join("\n"));
    if (ok) {
      setCopiedMd(true);
      window.setTimeout(() => setCopiedMd(false), 1600);
    }
  };

  const copySpanJson = async () => {
    if (!inspectedSpan) return;
    const payload =
      inspectedSpan.event.raw_verbatim_json ?? JSON.stringify(inspectedSpan.event, null, 2);
    const ok = await copyTextToClipboard(payload);
    if (ok) {
      setCopiedSpan(true);
      window.setTimeout(() => setCopiedSpan(false), 1600);
    }
  };

  const tickCount = zoom >= 16 ? 16 : zoom >= 4 ? 8 : 4;
  const axisTicks = Array.from({ length: tickCount + 1 }, (_, idx) =>
    formatDurationMs((totalMs * idx) / tickCount),
  );

  const shouldVirtualize = filteredSpans.length > VIRTUALIZE_THRESHOLD;
  const startIdx = shouldVirtualize
    ? Math.max(0, Math.floor(scrollTop / rowHeight) - OVERSCAN_ROWS)
    : 0;
  const endIdx = shouldVirtualize
    ? Math.min(filteredSpans.length, Math.ceil((scrollTop + viewportH) / rowHeight) + OVERSCAN_ROWS)
    : filteredSpans.length;
  const visibleSlice = filteredSpans.slice(startIdx, endIdx);
  const topSpacerPx = startIdx * rowHeight;
  const bottomSpacerPx = Math.max(0, (filteredSpans.length - endIdx) * rowHeight);

  const hudSpan = hoveredSpan ?? inspectedSpan;

  return (
    <div className={fullScreen ? "wf-workspace wf-workspace-full" : "wf-workspace"}>
      <div className="wf-header">
        <div className={sessionSignals.length > 0 ? "wf-title-group wf-title-crowded" : "wf-title-group"}>
          {!fullScreen ? (
            <button type="button" className="btn" onClick={onBack}>
              Sessions
            </button>
          ) : null}
          <span className="wf-title" title={session.title || session.external_session_id}>
            {session.title || session.external_session_id}
          </span>
          <span className="badge badge-accent">@{session.actor_handle}</span>
          <span className="badge hdr-extra">{session.harness}</span>
          {session.primary_model ? (
            <span className="badge hdr-extra">{session.primary_model}</span>
          ) : null}
          {counts.errors > 0 ? (
            <span className="badge badge-danger">{counts.errors} err</span>
          ) : null}
          {sessionSignals.filter(b => !findings.some(f => f.hit.signal_id === b.signal_id)).map((badge) => (
            <Pill
              key={badge.name}
              tone={severityTone(badge.severity)}
              title={`Signal ${badge.name} fired ${badge.count} time${badge.count === 1 ? "" : "s"} on this trace`}
            >
              {badge.name}
              {badge.count > 1 ? ` ×${badge.count}` : ""}
            </Pill>
          ))}
        </div>
        <div className="bar-group">
          {stale ? (
            <button
              type="button"
              className="btn btn-active"
              title="This trace received new spans while you were reading it"
              onClick={() => setAttempt((n) => n + 1)}
            >
              New spans · Reload
            </button>
          ) : null}
          {scoresOff ? null : (
            <button
              type="button"
              className="btn btn-primary"
              title="Promote this whole redacted trace into a dataset as an eval case"
              onClick={() => setPromotion({ eventUid: null, title: sessionName, what: "trace" })}
            >
              + Add to Dataset
            </button>
          )}
          <button
            type="button"
            className={fullScreen ? "btn btn-active" : "btn"}
            onClick={() => setFullScreen((v) => !v)}
            title="Toggle full-screen all-turns trace waterfall (shortcut: f)"
          >
            {fullScreen ? "Exit full screen" : "Full screen"}
          </button>
          <button type="button" className="btn" onClick={() => void copyMarkdown()}>
            {copiedMd ? "Copied MD" : "Copy MD"}
          </button>
          <ExportLink
            href={`/v1/export?format=parquet&session=${encodeURIComponent(session.session_uid)}`}
            onProblem={onProblem}
          >
            Parquet
          </ExportLink>
          <ExportLink
            href={`/v1/export?format=jsonl&session=${encodeURIComponent(session.session_uid)}`}
            onProblem={onProblem}
          >
            JSONL
          </ExportLink>
          <ExportLink
            href={`/v1/export?format=eval-cases&session=${encodeURIComponent(session.session_uid)}`}
            onProblem={onProblem}
          >
            Eval cases
          </ExportLink>
          <ExportLink
            href={`/v1/export?format=raw-bundle&session=${encodeURIComponent(session.session_uid)}`}
            onProblem={onProblem}
          >
            Raw zstd
          </ExportLink>
        </div>
      </div>

      <ErrorAlert error={hitError} />
      {findings.length > 0 && (
        <section className="finding-strip" aria-label="Signal findings">
          {findings.map((f) => (
            <FindingRow key={f.hit.hit_uid} finding={f} count={byEvent.size}
              onJump={jumpToFinding} onFilter={onlyFlagged} />
          ))}
        </section>
      )}

      <div className={showCostCell ? "summary-strip summary-strip-7" : "summary-strip"}>
        <div className="sum-cell">
          <span>Duration</span>
          <strong>{formatDurationMs(totalMs)}</strong>
        </div>
        <div className="sum-cell">
          <span>Spans</span>
          <strong>{counts.total.toLocaleString()}</strong>
        </div>
        <div className="sum-cell">
          <span>Input / Cache</span>
          <strong className="sum-acc">
            {session.input_tokens.toLocaleString()} ({formatCachePct(session)})
          </strong>
        </div>
        <div className="sum-cell">
          <span>Output</span>
          <strong>{session.output_tokens.toLocaleString()} tok</strong>
        </div>
        <div className="sum-cell">
          <span>Errors / Redacted</span>
          <strong className={counts.errors > 0 ? "sum-err" : undefined}>
            {counts.errors} err / {counts.redacted} red
          </strong>
        </div>
        <div className="sum-cell">
          <span>Files</span>
          <button
            type="button"
            className="dev-link"
            onClick={() => setShowFiles((v) => !v)}
          >
            {files_touched.length} {showFiles ? "(hide)" : "(show)"}
          </button>
        </div>
        {showCostCell ? (
          <div className="sum-cell">
            <span>Cost / Score</span>
            <button
              type="button"
              className="dev-link"
              aria-expanded={showScores}
              title="Show or hide the scores on this whole trace"
              onClick={() => setShowScores((v) => !v)}
            >
              <Cost record={session} detail /> / {formatScore(avgScore)}
            </button>
          </div>
        ) : null}
      </div>

      {showScores ? (
        <div className="scores-drawer">
          <ScorePanel
            loadError={scoresError}
            sessionUid={session.session_uid}
            eventUid={null}
            scores={traceScores}
            unsupported={scoresOff}
            onCreated={onScoreCreated}
            onDeleted={onScoreDeleted}
          />
        </div>
      ) : null}

      {showFiles && files_touched.length > 0 ? (
        <div className="files-drawer">
          <span className="muted">Files touched:</span>
          {files_touched.map(([path, op], idx) => (
            <span key={`${path}-${op}-${idx}`} className="badge">
              {path} ({op})
            </span>
          ))}
        </div>
      ) : null}

      <div className="wf-controls">
        <div className="bar-group">
          <div className="seg-group" role="group" aria-label="Filter spans">
            <button
              type="button"
              className="seg-btn"
              aria-pressed={spanFilter === "all"}
              onClick={() => setSpanFilter("all")}
            >
              All {counts.total}
            </button>
            <button
              type="button"
              className="seg-btn"
              aria-pressed={spanFilter === "tools"}
              onClick={() => setSpanFilter("tools")}
            >
              Tools {counts.tools}
            </button>
            <button
              type="button"
              className="seg-btn"
              aria-pressed={spanFilter === "errors"}
              onClick={() => setSpanFilter("errors")}
            >
              Errors {counts.errors}
            </button>
            <button
              type="button"
              className="seg-btn"
              aria-pressed={spanFilter === "redacted"}
              onClick={() => setSpanFilter("redacted")}
            >
              Redacted {counts.redacted}
            </button>
            {findings.length > 0 && (
              <button type="button" className="seg-btn" aria-pressed={spanFilter === "flagged"}
                onClick={onlyFlagged}>Flagged {byEvent.size}</button>
            )}
            {counts.empty > 0 ? (
              <button
                type="button"
                className="seg-btn"
                aria-pressed={spanFilter === "empty"}
                onClick={() => setSpanFilter("empty")}
                title="Internal records without text. Exports keep them."
              >
                Empty {counts.empty}
              </button>
            ) : null}
          </div>

          <input
            className="input input-sm"
            placeholder="Filter spans..."
            value={spanSearch}
            onChange={(e) => setSpanSearch(e.target.value)}
            aria-label="Filter spans by text"
          />

          {counts.errors > 0 ? (
            <button
              type="button"
              className="btn btn-danger"
              onClick={jumpNextError}
              title="Jump to next tool error (shortcut: e)"
            >
              Next error
            </button>
          ) : null}
        </div>

        <div className="bar-group">
          {hasTtft ? (
            <span className="pill" title="The orange tick inside a bar marks the time to first token">
              <svg className="ttft-key" viewBox="0 0 14 10" width="14" height="10" aria-hidden="true">
                <rect className="wf-bar-llm" x="0" y="2" width="14" height="6" rx="1" />
                <line className="wf-bar-ttft" x1="5" x2="5" y1="0" y2="10" />
              </svg>
              TTFT
            </span>
          ) : null}
          {nested ? (
            <button
              type="button"
              className="btn"
              disabled={!canFold}
              title={
                canFold
                  ? "Fold or unfold every span that has spans inside it"
                  : "Folding works on the whole tree: clear the filter and the search first"
              }
              onClick={() => setFolded(folded.size > 0 ? EMPTY_SET : new Set(parents))}
            >
              {folded.size > 0 ? "Expand all" : "Collapse all"}
            </button>
          ) : null}
          <div className="seg-group" role="group" aria-label="Horizontal timeline zoom">
            {ZOOM_LEVELS.map((lvl) => (
              <button
                key={lvl}
                type="button"
                className="seg-btn"
                aria-pressed={zoom === lvl}
                onClick={() => setZoom(lvl)}
              >
                {lvl === 1 ? "Fit" : `${lvl}x`}
              </button>
            ))}
          </div>

          <button
            type="button"
            className={denseRows ? "btn btn-active" : "btn"}
            aria-pressed={denseRows}
            onClick={() => setDenseRows((v) => !v)}
          >
            Dense
          </button>

          <button
            type="button"
            className={compactLabels ? "btn btn-active" : "btn"}
            aria-pressed={compactLabels}
            onClick={() => setCompactLabels((v) => !v)}
            title="Collapse span summary column to maximize horizontal timeline width"
          >
            {compactLabels ? "Show labels" : "Wide timeline"}
          </button>
        </div>
      </div>

      <div className="minimap-band">
        <div className="minimap-head">
          <span>
            ALL TURNS OVERVIEW ({filteredSpans.length.toLocaleString()} spans
            {counts.empty > 0 && spanFilter !== "empty" ? `, ${emptyRecordsHidden(counts.empty)}` : ""}
            , click any bar to inspect)
          </span>
          <span className="minimap-hud">
            {hudSpan
              ? `#${String(hudSpan.event.seq_num).padStart(2, "0")} ${hudSpan.kindLabel} (+${formatDurationMs(hudSpan.offsetMs)}) ${hudSpan.summary.slice(0, 72)}`
              : "Hover or click any turn bar to open the side inspection pane"}
          </span>
        </div>
        <svg
          className="minimap-svg"
          viewBox="0 0 1000 26"
          preserveAspectRatio="none"
          role="img"
          aria-label="All turns overview strip"
        >
          {minimapSlots.map((slot) => {
            const barH =
              slot.tone === "err" ? 22 : slot.tone === "asst" || slot.tone === "llm" ? 18 : 13;
            const barY = 24 - barH;
            const cls = [
              "mm-bar",
              `mm-${slot.tone}`,
              slot.selected ? "mm-selected" : "",
            ]
              .filter(Boolean)
              .join(" ");
            return (
              <g key={slot.key}>
                <rect
                  className={cls}
                  x={slot.x}
                  y={barY}
                  width={slot.width}
                  height={barH}
                  onMouseEnter={() => setHoveredSpan(slot.span)}
                  onMouseLeave={() => setHoveredSpan(null)}
                  onClick={() => {
                    const pos = filteredSpans.findIndex(
                      (s) => s.event.event_uid === slot.span.event.event_uid,
                    );
                    if (pos >= 0) openSpan(slot.span, pos, true);
                  }}
                />
                {slot.flagged && (
                  <path className="mm-flag" d="M0 11V1H9L7 4L9 7H0"
                    transform={`translate(${Math.min(990, slot.x + slot.width / 2 - 1)} 0)`}
                    onClick={() => openSpan(slot.flagged!, filteredSpans.indexOf(slot.flagged!), true)}>
                    <title>Flagged span #{slot.flagged.event.seq_num}</title>
                  </path>
                )}
                {slot.hasRedaction ? (
                  <circle
                    className="mm-red-dot"
                    cx={slot.x + slot.width / 2}
                    cy={3}
                    r={2.2}
                  />
                ) : null}
              </g>
            );
          })}
        </svg>
      </div>

      <div className="wf-stage">
        <div
          ref={scrollRef}
          className={[
            "wf-scroll",
            `wf-zoom-${zoom}`,
            denseRows ? "wf-dense" : "",
            compactLabels ? "wf-compact-labels" : "",
            nested ? "wf-nested" : "",
          ]
            .filter(Boolean)
            .join(" ")}
          onScroll={(ev) => {
            if (shouldVirtualize) {
              setScrollTop(ev.currentTarget.scrollTop);
            }
          }}
        >
          <div className="wf-canvas">
            <div className="wf-row-head">
              <div className="wf-sticky-left">
                <span className="wf-seq">SEQ</span>
                <span className="wf-kind">KIND</span>
                <span className="wf-summary">OPERATION / SUMMARY</span>
              </div>
              <div className="wf-track-head">
                {axisTicks.map((lbl, idx) => (
                  <span key={`${lbl}-${idx}`}>{lbl}</span>
                ))}
              </div>
              <div className="wf-dur-head">TIME</div>
            </div>

            {filteredSpans.length === 0 ? (
              <div className="empty-state">No spans match the current filter.</div>
            ) : (
              <>
                {topSpacerPx > 0 ? (
                  <svg
                    className="wf-spacer"
                    width="1"
                    height={topSpacerPx}
                    aria-hidden="true"
                  />
                ) : null}

                {visibleSlice.map((span, slicePos) => {
                  const pos = startIdx + slicePos;
                  const isSelected = span.event.event_uid === inspectedUid;
                  const link = familyLinks.get(span.event.event_uid);
                  const isFolded = canFold && folded.has(span.event.event_uid);
                  const inside = hiddenUnder.get(span.event.event_uid) ?? 0;
                  const flags = byEvent.get(span.event.event_uid);
                  const rowScore = averageScore(scoreOfSpan.get(span.event.event_uid) ?? []);
                  const rowCls = [
                    "wf-row",
                    span.kindTone === "err" ? "wf-row-err" : "",
                    isSelected ? "wf-row-selected" : "",
                  ]
                    .filter(Boolean)
                    .join(" ");

                  return (
                    <div
                      key={span.event.event_uid}
                      className={rowCls}
                      role="button"
                      tabIndex={0}
                      onMouseEnter={() => setHoveredSpan(span)}
                      onMouseLeave={() => setHoveredSpan(null)}
                      onClick={() => openSpan(span, pos, false)}
                      onKeyDown={(ev) => {
                        if (ev.key === "Enter" || ev.key === " ") {
                          ev.preventDefault();
                          openSpan(span, pos, false);
                        }
                      }}
                    >
                      <div className="wf-sticky-left">
                        <span className="wf-seq">
                          #{String(span.event.seq_num).padStart(2, "0")}
                        </span>
                        {nested ? (
                          <span
                            className={`wf-indent wf-depth-${Math.min(span.depth, MAX_SPAN_DEPTH)}`}
                          >
                            {span.hasChildren ? (
                              <button
                                type="button"
                                className="wf-fold"
                                disabled={!canFold}
                                aria-expanded={!isFolded}
                                aria-label={isFolded ? "Unfold the spans inside" : "Fold the spans inside"}
                                onClick={(ev) => {
                                  ev.stopPropagation();
                                  toggleFold(span.event.event_uid);
                                }}
                                onKeyDown={(ev) => ev.stopPropagation()}
                              >
                                <Chevron open={!isFolded} />
                              </button>
                            ) : null}
                          </span>
                        ) : null}
                        <span className="wf-kind">
                          <span className={`kind-chip kind-${span.kindTone}`}>{span.kindLabel}</span>
                        </span>
                        <span className="wf-summary" title={span.summary}>
                          {span.summary}
                        </span>
                        {flags?.length ? (
                          <span className={`row-flag finding-${severityTone(flags[0]!.hit.severity)}`}
                            title={flags.map(f => f.hit.signal_name).join(", ")}>
                            <Flag/><span>{flags[0]!.hit.signal_name}{flags.length > 1 ? ` +${flags.length-1}` : ""}</span>
                          </span>
                        ) : null}
                        {inside > 0 ? (
                          <span className="pill wf-inside" title={`${inside} spans folded inside`}>
                            +{inside}
                          </span>
                        ) : null}
                        {rowScore !== null ? (
                          <span
                            className={`pill pill-${scoreTone(rowScore)} wf-score`}
                            title="Average of the scores on this span"
                          >
                            {formatScore(rowScore)}
                          </span>
                        ) : null}
                        {link ? (
                          <button
                            type="button"
                            className="dev-link wf-link"
                            title={link.name}
                            onClick={(ev) => {
                              ev.stopPropagation();
                              onOpen(link.uid);
                            }}
                            onKeyDown={(ev) => ev.stopPropagation()}
                          >
                            Open<span className="wide-only"> {link.what}</span>
                          </button>
                        ) : null}
                      </div>

                      <div className="wf-track-cell">
                        <svg
                          className="wf-bar-svg"
                          viewBox="0 0 1000 16"
                          preserveAspectRatio="none"
                          aria-hidden="true"
                        >
                          <rect
                            className={`wf-bar-${span.barTone}`}
                            x={span.startUnit}
                            y="3"
                            width={span.widthUnit}
                            height="10"
                            rx="2"
                          />
                          {span.ttftUnit !== null ? (
                            <line
                              className="wf-bar-ttft"
                              x1={span.ttftUnit}
                              x2={span.ttftUnit}
                              y1="1"
                              y2="15"
                            >
                              <title>{`Time to first token: ${formatDurationMs(span.event.ttft_ms ?? 0)}`}</title>
                            </line>
                          ) : null}
                          {span.event.redaction_count > 0 ? (
                            <rect
                              className="wf-bar-red"
                              x={Math.min(994, span.startUnit + span.widthUnit / 2 - 2)}
                              y="1"
                              width="4"
                              height="14"
                              rx="1"
                            />
                          ) : null}
                        </svg>
                        <span className="wf-hover-hint">Inspect</span>
                      </div>

                      <div className="wf-dur-cell">{formatDurationMs(span.durationMs)}</div>
                    </div>
                  );
                })}

                {bottomSpacerPx > 0 ? (
                  <svg
                    className="wf-spacer"
                    width="1"
                    height={bottomSpacerPx}
                    aria-hidden="true"
                  />
                ) : null}
              </>
            )}
          </div>
        </div>

        {inspectedSpan ? (
          <aside
            className="pullout-drawer"
            aria-label={`Event #${inspectedSpan.event.seq_num} inspection pane`}
          >
            <div
              className={
                inspectedSpan.kindTone === "err"
                  ? "pullout-head pullout-head-err"
                  : "pullout-head"
              }
            >
              <div className="pullout-title">
                <span>SPAN #{String(inspectedSpan.event.seq_num).padStart(2, "0")}</span>
                <span>{inspectedSpan.kindLabel}</span>
                {inspectedSpan.event.redaction_count > 0 ? (
                  <span className="badge badge-accent">
                    {inspectedSpan.event.redaction_count} redacted
                  </span>
                ) : null}
              </div>
              <div className="bar-group">
                <button
                  type="button"
                  className="btn"
                  disabled={inspectedIdx <= 0}
                  onClick={() => {
                    const prev = filteredSpans[inspectedIdx - 1];
                    if (prev) openSpan(prev, inspectedIdx - 1, true);
                  }}
                >
                  Prev
                </button>
                <button
                  type="button"
                  className="btn"
                  disabled={inspectedIdx < 0 || inspectedIdx >= filteredSpans.length - 1}
                  onClick={() => {
                    const next = filteredSpans[inspectedIdx + 1];
                    if (next) openSpan(next, inspectedIdx + 1, true);
                  }}
                >
                  Next
                </button>
                <button
                  type="button"
                  className="btn"
                  onClick={() => setInspectedUid(null)}
                  aria-label="Close inspection pane"
                >
                  Close
                </button>
              </div>
            </div>

            <div className="pullout-body" tabIndex={0} key={inspectedSpan.event.event_uid}>
              {byEvent.get(inspectedSpan.event.event_uid)?.map(f => (
                <FindingRow key={f.hit.hit_uid} finding={f} event={inspectedSpan.event} />
              ))}
              <div className="kv-grid">
                <span className="kv-k">Timestamp</span>
                <span className="kv-v">
                  {inspectedSpan.event.occurred_at.slice(0, 19).replace("T", " ")} UTC (+
                  {formatDurationMs(inspectedSpan.offsetMs)})
                </span>
                <span className="kv-k">Duration</span>
                <span className="kv-v">{formatDurationMs(inspectedSpan.durationMs)}</span>
                {inspectedParent ? (
                  <>
                    <span className="kv-k">Parent span</span>
                    <span className="kv-v">
                      <button
                        type="button"
                        className="dev-link"
                        title={inspectedParent.summary}
                        onClick={() =>
                          openSpan(inspectedParent, filteredSpans.indexOf(inspectedParent), true)
                        }
                      >
                        #{String(inspectedParent.event.seq_num).padStart(2, "0")}{" "}
                        {inspectedParent.kindLabel}
                      </button>
                    </span>
                  </>
                ) : null}
                <span className="kv-k">Origin dev</span>
                <span className="kv-v">
                  @{session.actor_handle} ({session.harness} / {session.visibility})
                </span>
                <span className="kv-k">Model</span>
                <span className="kv-v">
                  {inspectedSpan.event.model ?? session.primary_model ?? "-"}
                </span>
                <span className="kv-k">Event kind</span>
                <span className="kv-v">
                  {inspectedSpan.event.event_kind}
                  {inspectedSpan.event.tool_name ? ` / ${inspectedSpan.event.tool_name}` : ""}
                </span>
                {inspectedLink ? (
                  <>
                    <span className="kv-k">{inspectedLink.what}</span>
                    <span className="kv-v">
                      <button
                        type="button"
                        className="dev-link"
                        onClick={() => onOpen(inspectedLink.uid)}
                      >
                        {inspectedLink.name}
                      </button>
                    </span>
                  </>
                ) : null}
                <span className="kv-k">Redactions</span>
                <span className="kv-v">
                  {inspectedSpan.event.redaction_count} in span ({counts.redactionTotal} in session
                  {counts.redacted > 0
                    ? ` across ${counts.redacted} ${counts.redacted === 1 ? "span" : "spans"}`
                    : ""}
                  )
                </span>
              </div>

              <div className="pill-row">
                {isNumber(inspectedSpan.event.ttft_ms) ? (
                  <Pill tone="warn" title="Time to first token">
                    TTFT: {formatDurationMs(inspectedSpan.event.ttft_ms)}
                  </Pill>
                ) : null}
                {isNumber(inspectedSpan.event.cost_usd) ? (
                  <Pill>
                    Cost: <Cost record={inspectedSpan.event} detail />
                  </Pill>
                ) : null}
                {session.redactor_version ? (
                  <Pill
                    tone="ok"
                    title={`Secrets were masked on the developer's machine by redactor ${session.redactor_version} before this span was uploaded. ${inspectedSpan.event.redaction_count} masked in this span.`}
                  >
                    redaction proof ✓ · redactor {session.redactor_version}
                  </Pill>
                ) : (
                  <Pill title="This session was stored without a redactor version">no redaction proof</Pill>
                )}
              </div>

              <ScorePanel
                loadError={scoresError}
                key={inspectedSpan.event.event_uid}
                sessionUid={session.session_uid}
                eventUid={inspectedSpan.event.event_uid}
                scores={inspectedScores}
                unsupported={scoresOff}
                onCreated={onScoreCreated}
                onDeleted={onScoreDeleted}
              />

              {inspectedSpan.event.error_summary ? (
                <div>
                  <div className="sec-lbl">Error Summary</div>
                  <div className="alert alert-danger">
                    {renderRedactedText(inspectedSpan.event.error_summary)}
                  </div>
                </div>
              ) : null}

              {inspectedText ? (
                <div>
                  <div className="sec-lbl">Redacted Output</div>
                  <div className="event-body-box">
                    <OutputText text={inspectedText} />
                  </div>
                </div>
              ) : null}

              {inspectedSpan.event.raw_verbatim_json ? (
                <div>
                  <div className="sec-lbl">Verbatim Post-Redaction JSON</div>
                  <pre tabIndex={0}>
                    <RawJson raw={inspectedSpan.event.raw_verbatim_json} />
                  </pre>
                </div>
              ) : null}
            </div>

            <div className="pullout-foot">
              <button type="button" className="btn" onClick={() => void copySpanJson()}>
                {copiedSpan ? "Copied span JSON" : "Copy span JSON"}
              </button>
              {scoresOff ? null : (
                <button
                  type="button"
                  className="btn btn-primary"
                  title="Promote this redacted span into a dataset as an eval case"
                  onClick={() =>
                    setPromotion({
                      eventUid: inspectedSpan.event.event_uid,
                      title: `${sessionName} · #${inspectedSpan.event.seq_num} ${inspectedSpan.kindLabel}`,
                      what: "span",
                    })
                  }
                >
                  + Add to Dataset
                </button>
              )}
              <ExportLink
                href={`/v1/export?format=eval-cases&session=${encodeURIComponent(session.session_uid)}`}
                onProblem={onProblem}
              >
                Export Eval cases
              </ExportLink>
            </div>
          </aside>
        ) : null}
      </div>

      <div className="wf-foot">
        <span>
          j/k move   Enter inspect   e next error   f full screen   +/- horizontal zoom   Esc close
        </span>
        <span>
          scroll horizontally to pan timeline ({zoom === 1 ? "Fit" : `${zoom}x`})
        </span>
      </div>

      {promotion ? (
        <AddToDatasetModal
          events={events}
          sessionUid={session.session_uid}
          eventUid={promotion.eventUid}
          defaultTitle={promotion.title}
          what={promotion.what}
          onClose={() => setPromotion(null)}
          onAdded={onDatasetsChanged}
          showToast={showToast}
        />
      ) : null}
    </div>
  );
}

function FailuresView({
  onProblem,
}: {
  readonly onProblem: (message: AlertMessage | null) => void;
}) {
  const [items, setItems] = useState<ReadonlyArray<FailureAggregate>>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [offline, setOffline] = useState(false);

  const load = useCallback(() => {
    void fetchFailures(50)
      .then((rows) => {
        setItems(rows);
        setError(null);
        setOffline(false);
      })
      .catch((err) => {
        setError(errorText(err, "Failed to load failures."));
        setOffline(isUnreachable(err));
      })
      .finally(() => setLoading(false));
  }, []);

  useEffect(load, [load]);
  useReconnect(offline, setOffline, load);

  return (
    <div className="panel">
      <div className="panel-head">
        <strong>Recurring tool failures</strong>
        <ExportLink href="/v1/export?format=eval-cases&has_error=true" onProblem={onProblem}>
          Export eval cases (JSONL)
        </ExportLink>
      </div>
      <ErrorAlert error={error} />
      <div className="table-wrap">
        {loading ? (
          <div className="empty-state">Loading failure clusters...</div>
        ) : items.length === 0 && error ? null : items.length === 0 ? (
          <div className="empty-state">No recurring tool failures recorded yet.</div>
        ) : (
          <table className="std-table">
            <thead>
              <tr>
                <th>Harness</th>
                <th>Tool</th>
                <th>Occurrences</th>
                <th>Sample error</th>
                <th>Last seen</th>
              </tr>
            </thead>
            <tbody>
              {items.map((item) => (
                <tr key={`${item.harness}-${item.error_fingerprint}`}>
                  <td>
                    <span className="badge">{item.harness}</span>
                  </td>
                  <td className="mono">{item.tool_name}</td>
                  <td>
                    <span className="badge badge-danger">{item.occurrences}</span>
                  </td>
                  <td>{renderRedactedText(item.sample_summary)}</td>
                  <td className="mono muted">{item.last_seen_at.slice(0, 19).replace("T", " ")}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>
    </div>
  );
}

interface HarnessSpec {
  readonly slug: string;
  readonly name: string;
  readonly defaultPaths: string;
  readonly placeholder: string;
}

const HARNESS_SPECS: ReadonlyArray<HarnessSpec> = [
  {
    slug: "claude-code",
    name: "Claude Code",
    defaultPaths: "~/.claude/projects/*/*.jsonl",
    placeholder: "~/claude-work",
  },
  {
    slug: "codex",
    name: "Codex CLI",
    defaultPaths: "~/.codex/sessions/**/rollout-*.jsonl",
    placeholder: "~/codex-work",
  },
  {
    slug: "cursor",
    name: "Cursor",
    defaultPaths: "~/.config/Cursor/User/globalStorage/state.vscdb",
    placeholder: "~/Library/Application Support/Cursor/User",
  },
  {
    slug: "copilot",
    name: "GitHub Copilot (VS Code)",
    defaultPaths: "<Code>/User/workspaceStorage/*/chatSessions/*.{jsonl,json}",
    placeholder: "~/.config/Code - Insiders/User",
  },
  {
    slug: "gemini-cli",
    name: "Gemini CLI",
    defaultPaths: "~/.gemini/tmp/*/chats/session-*.json",
    placeholder: "~/gemini-work",
  },
  {
    slug: "opencode",
    name: "OpenCode",
    defaultPaths: "~/.local/share/opencode/opencode.db",
    placeholder: "/data/opencode",
  },
  {
    slug: "cline",
    name: "Cline / Roo / Kilo",
    defaultPaths: "<Code|Cursor>/User/globalStorage/{claude-dev,roo-cline,kilo-code}/tasks/*",
    placeholder: "~/.config/VSCodium/User",
  },
  {
    slug: "pi",
    name: "Pi",
    defaultPaths: "~/.pi/agent/sessions/**/*.jsonl",
    placeholder: "~/pi-work",
  },
  {
    slug: "amp",
    name: "Amp",
    defaultPaths: "~/.local/share/amp/threads/T-*.json",
    placeholder: "/data/amp/threads",
  },
  {
    slug: "goose",
    name: "Goose",
    defaultPaths: "~/.local/share/goose/sessions/sessions.db (+ *.jsonl)",
    placeholder: "/data/goose/sessions",
  },
  {
    slug: "grok",
    name: "Grok Build (terminal)",
    defaultPaths: "~/.grok/sessions/*/*/updates.jsonl or ~/.grok/agent-host/sessions/*/session.sqlite",
    placeholder: "/data/grok",
  },
  {
    slug: "antigravity",
    name: "Antigravity",
    defaultPaths: "~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript_full.jsonl",
    placeholder: "~/antigravity-brain",
  },
];

function shellQuoteArg(raw: string): string {
  if (/^[A-Za-z0-9_./:~=-]+$/.test(raw)) {
    return raw;
  }
  return `"${raw.replace(/["\\$`]/g, "\\$&")}"`;
}

function loadSavedAdminCustomDirs(): Record<string, ReadonlyArray<string>> {
  try {
    const raw = window.localStorage.getItem("tk_admin_custom_dirs");
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== "object") return {};
    const out: Record<string, ReadonlyArray<string>> = {};
    for (const [k, v] of Object.entries(parsed as Record<string, unknown>)) {
      if (Array.isArray(v)) {
        const clean = v.filter((x): x is string => typeof x === "string" && x.trim().length > 0);
        if (clean.length > 0) out[k] = clean;
      }
    }
    return out;
  } catch {
    return {};
  }
}

const TOKEN_USES = [
  ["ingest", "A developer’s machine", "Upload traces, score spans, add cases and submit eval runs. No access to trace contents."],
  ["read", "CI, dashboards or an MCP agent", "Read, search, export and query visible traces. Can propose rules but cannot approve them or submit runs."],
  ["admin", "Server automation", "Manage tokens and signal rules, approve proposals and access archive data."],
] as const;

function AdminView() {
  const [data, setData] = useState<AdminOverview | null>(null);
  const [actorHandle, setActorHandle] = useState("");
  const [scope, setScope] = useState("ingest");
  const [minting, setMinting] = useState(false);
  const validActor = /^[a-zA-Z0-9._-]{2,32}$/.test(actorHandle.trim());
  const [minted, setMinted] = useState<(MintedTokenResponse & { readonly actor: string }) | null>(null);
  const [copiedCmd, setCopiedCmd] = useState(false);
  const [copiedAddCmd, setCopiedAddCmd] = useState(false);
  const [customDirs, setCustomDirs] = useState<Record<string, ReadonlyArray<string>>>(
    loadSavedAdminCustomDirs,
  );
  const [selectedHarness, setSelectedHarness] = useState("claude-code");
  const [newDirInput, setNewDirInput] = useState("");
  const dirInputRef = useRef<HTMLInputElement | null>(null);
  const [error, setError] = useState<AlertMessage | null>(null);
  const [offline, setOffline] = useState(false);
  const [confirmingRevoke, setConfirmingRevoke] = useState<string | null>(null);
  const [mintError, setMintError] = useState<AlertMessage | null>(null);
  const [revokeError, setRevokeError] = useState<ActionError | null>(null);
  const mintedRef = useRef<HTMLDivElement>(null);

  useLayoutEffect(() => {
    if (minted) mintedRef.current?.scrollIntoView({ block: "center" });
  }, [minted]);

  const load = useCallback(async () => {
    try {
      setData(await fetchAdminOverview());
      setError(null);
      setOffline(false);
    } catch (err) {
      setError(errorText(err, "Failed to load admin overview."));
      setOffline(isUnreachable(err));
    }
  }, []);

  const reconnect = useCallback(() => void load(), [load]);
  useReconnect(offline, setOffline, reconnect);

  useEffect(() => {
    void load();
  }, [load]);

  const updateCustomDirs = (next: Record<string, ReadonlyArray<string>>) => {
    setCustomDirs(next);
    try {
      window.localStorage.setItem("tk_admin_custom_dirs", JSON.stringify(next));
    } catch {
      // why: ignore storage quota failures in restricted private browser windows
    }
  };

  const handleAddCustomDir = (ev: FormEvent) => {
    ev.preventDefault();
    const cleaned = newDirInput.trim();
    if (!cleaned) return;
    const prev = customDirs[selectedHarness] ?? [];
    if (!prev.includes(cleaned)) {
      updateCustomDirs({ ...customDirs, [selectedHarness]: [...prev, cleaned] });
    }
    setNewDirInput("");
  };

  const handleRemoveCustomDir = (slug: string, dirPath: string) => {
    const prev = customDirs[slug] ?? [];
    const remaining = prev.filter((d) => d !== dirPath);
    const next = { ...customDirs };
    if (remaining.length === 0) {
      delete next[slug];
    } else {
      next[slug] = remaining;
    }
    updateCustomDirs(next);
  };

  const handleMint = async (ev: FormEvent) => {
    ev.preventDefault();
    setMintError(null);
    setMinted(null);
    setCopiedCmd(false);
    if (minting || !validActor) return;
    setMinting(true);
    const trimmedActor = actorHandle.trim().toLowerCase();
    try {
      const res = await mintAdminToken(trimmedActor, scope);
      setMinted({ ...res, actor: trimmedActor });
      setActorHandle("");
      await load();
    } catch (err) {
      setMintError(errorText(err, "Failed to mint token."));
    } finally {
      setMinting(false);
    }
  };

  const handleRevoke = async (tokenId: string) => {
    setRevokeError(null);
    setConfirmingRevoke(null);
    try {
      await revokeAdminToken(tokenId);
      setMinted((current) => current?.token_id === tokenId ? null : current);
      await load();
    } catch (err) {
      setRevokeError({ id: tokenId, message: errorText(err, "Failed to revoke token.") });
    }
  };

  const serverOrigin = window.location.origin;

  const extraFlagList = useMemo(() => {
    const flags: string[] = [];
    for (const spec of HARNESS_SPECS) {
      for (const dir of customDirs[spec.slug] ?? []) {
        if (spec.slug === "claude-code") {
          flags.push(`--claude-dir ${shellQuoteArg(dir)}`);
        } else {
          flags.push(`--harness-dir ${shellQuoteArg(`${spec.slug}=${dir}`)}`);
        }
      }
    }
    return flags;
  }, [customDirs]);

  const extraFlagsSuffix = extraFlagList.length > 0 ? ` \\\n  ${extraFlagList.join(" ")}` : "";

  const onboardCmd = minted
    ? minted.scope === "ingest"
      ? `tapekeep connect --url ${serverOrigin} --token "${minted.plaintext}"${extraFlagsSuffix}`
      : minted.scope === "admin"
        ? `export TAPEKEEP_TOKEN=${shellQuoteArg(minted.plaintext)}`
        : `tapekeep login --url ${serverOrigin} --read-token "${minted.plaintext}"\ntapekeep mcp config --client claude-code --write`
    : "";

  const additiveHarnessCmd = useMemo(() => {
    const lines: string[] = [];
    for (const spec of HARNESS_SPECS) {
      for (const dir of customDirs[spec.slug] ?? []) {
        lines.push(`tapekeep harnesses add ${spec.slug} ${shellQuoteArg(dir)}`);
      }
    }
    if (lines.length === 0) {
      return "tapekeep harnesses add";
    }
    return lines.join("\n");
  }, [customDirs]);

  const activeHarnessSpec =
    HARNESS_SPECS.find((s) => s.slug === selectedHarness) ?? HARNESS_SPECS[0];

  const copyOnboard = async () => {
    if (!onboardCmd) return;
    const ok = await copyTextToClipboard(onboardCmd);
    if (ok) {
      setCopiedCmd(true);
      window.setTimeout(() => setCopiedCmd(false), 1600);
    }
  };

  const copyAddCmd = async () => {
    const ok = await copyTextToClipboard(additiveHarnessCmd);
    if (ok) {
      setCopiedAddCmd(true);
      window.setTimeout(() => setCopiedAddCmd(false), 1600);
    }
  };

  return (
    <div>
      <ErrorAlert error={error} />
      {minted ? (
        <div className="onboard-box" ref={mintedRef}>
          <div className="onboard-head">
            <strong>
              Minted {minted.scope} token for @{minted.actor} (shown once)
            </strong>
            <button type="button" className="btn btn-primary" onClick={() => void copyOnboard()}>
              {copiedCmd ? "Copied setup command" : "Copy setup command"}
            </button>
          </div>
          <p className="muted">
            Copy it now and share it only through a trusted channel. If it leaks, revoke it below.
          </p>
          <div className="bar-group">
            <code className="token-plain">{minted.plaintext}</code>
            <CopyButton key={minted.token_id} text={minted.plaintext} label="Copy token" />
            <button type="button" className="btn" onClick={() => setMinted(null)}>Done</button>
          </div>
          <p className="muted">
            {minted.scope === "ingest" ? "Connect a developer laptop" : minted.scope === "read" ? "Sign in and set up Claude Code over MCP" : "Use in a trusted shell on the configured server"}
          </p>
          <pre>{onboardCmd}</pre>
        </div>
      ) : null}

      <div className="panel">
        <div className="panel-head">
          <strong>Harnesses &amp; collector paths</strong>
          <span className="muted">Client-side read-only scrape locations</span>
        </div>
        <div className="p-md">
          <p className="muted harness-setup-intro">
            By default, the thin <code>tapekeep</code> client scans each harness&apos;s standard
            location on developer laptops and streams redacted traces here in the background. Add
            extra directories per harness whenever your team uses custom profiles or multiple
            accounts, or run <code>tapekeep harnesses add</code> interactively on any machine.
          </p>

          <form className="bar-group harness-add-form" onSubmit={handleAddCustomDir}>
            <select
              className="select"
              aria-label="Select harness for custom folder"
              value={selectedHarness}
              onChange={(e) => setSelectedHarness(e.target.value)}
            >
              {HARNESS_SPECS.map((spec) => (
                <option key={spec.slug} value={spec.slug}>
                  {spec.name} ({spec.slug})
                </option>
              ))}
            </select>
            <input
              ref={dirInputRef}
              className="input harness-dir-input"
              placeholder={activeHarnessSpec ? `e.g. ${activeHarnessSpec.placeholder}` : "~/path"}
              value={newDirInput}
              onChange={(e) => setNewDirInput(e.target.value)}
            />
            <button type="submit" className="btn btn-primary">
              Add folder
            </button>
          </form>
        </div>

        <div className="table-wrap">
          <table className="std-table">
            <thead>
              <tr>
                <th>Harness</th>
                <th>Standard default path</th>
                <th>Extra folders (additive)</th>
                <th>Action</th>
              </tr>
            </thead>
            <tbody>
              {HARNESS_SPECS.map((spec) => {
                const extras = customDirs[spec.slug] ?? [];
                return (
                  <tr key={spec.slug}>
                    <td>
                      <div className="harness-cell-name">{spec.name}</div>
                      <div className="mono muted harness-cell-slug">{spec.slug}</div>
                    </td>
                    <td>
                      <div className="mono harness-default-path">{spec.defaultPaths}</div>
                    </td>
                    <td>
                      {extras.length === 0 ? (
                        <span className="muted">Default only</span>
                      ) : (
                        <div className="dir-chip-list">
                          {extras.map((dir) => (
                            <span key={dir} className="dir-chip">
                              <span className="mono">{dir}</span>
                              <button
                                type="button"
                                className="dir-chip-rm"
                                aria-label={`Remove ${dir} from ${spec.name}`}
                                onClick={() => handleRemoveCustomDir(spec.slug, dir)}
                              >
                                x
                              </button>
                            </span>
                          ))}
                        </div>
                      )}
                    </td>
                    <td>
                      <button
                        type="button"
                        className="btn"
                        onClick={() => {
                          setSelectedHarness(spec.slug);
                          dirInputRef.current?.focus();
                        }}
                      >
                        + Add
                      </button>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>

        <div className="harness-cmd-foot">
          <div className="harness-cmd-head">
            <span className="mono muted">
              {extraFlagList.length > 0
                ? `Run on an existing laptop (${extraFlagList.length} extra folder${extraFlagList.length === 1 ? "" : "s"}, hot-reloaded in 5s)`
                : "Interactive CLI folder setup on any developer laptop"}
            </span>
            <button type="button" className="btn" onClick={() => void copyAddCmd()}>
              {copiedAddCmd ? "Copied" : "Copy command"}
            </button>
          </div>
          <pre className="harness-cmd-pre">{additiveHarnessCmd}</pre>
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">
          <strong>Mint scoped bearer token</strong>
        </div>
        <div className="p-md">
          <form className="form-stack mint-form" onSubmit={(e) => void handleMint(e)}>
            <strong>What will use it?</strong>
            <div className="guide-three" role="group" aria-label="Token scope">
              {TOKEN_USES.map(([value, title, hint]) => (
                <button key={value} type="button" className="guide-card" aria-pressed={scope === value}
                  onClick={() => setScope(value)}>
                  <strong>{title} <Pill tone={value === "admin" ? "danger" : "cobalt"}>{value}</Pill></strong>
                  <span>{hint}</span>
                </button>
              ))}
            </div>
            {scope === "admin" && <div className="alert alert-danger">Anyone with this token can manage the server.</div>}
            <Field label="Who is it for?" hint={actorHandle && !validActor
              ? "Use 2 to 32 letters, digits, dots, dashes or underscores."
              : scope === "ingest" ? "Traces are filed under this actor handle." : "The token uses this actor’s permissions."}>
              <input className="input" placeholder="Actor handle (e.g. alice)" value={actorHandle}
                autoComplete="off" spellCheck={false} aria-invalid={!!actorHandle && !validActor}
                onChange={e => setActorHandle(e.target.value)} required />
            </Field>
            <div className="guide-line">
              <span className="form-hint">The token stays valid until revoked.</span>
              <button type="submit" className="btn btn-primary" disabled={minting || !validActor}>
                {minting ? "Creating…" : `Create ${scope} token`}
              </button>
            </div>
          </form>
          <ErrorAlert error={mintError} className="mt-sm" />
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">
          <strong>Scoped tokens</strong>
        </div>
        <div className="table-wrap">
          <table className="std-table">
            <thead>
              <tr>
                <th>Prefix</th>
                <th>Actor</th>
                <th>Scope</th>
                <th>Status</th>
                <th>Action</th>
              </tr>
            </thead>
            <tbody>
              {(data?.tokens ?? []).map((tok) => (
                <tr key={tok.token_id}>
                  <td className="mono">{tok.token_prefix}</td>
                  <td className="mono">{tok.actor_handle}</td>
                  <td>
                    <span className="badge">{tok.scope}</span>
                  </td>
                  <td>
                    {tok.revoked_at ? (
                      <span className="badge badge-danger">revoked</span>
                    ) : (
                      <span className="badge badge-ok">active</span>
                    )}
                  </td>
                  <td>
                    {tok.revoked_at ? (
                      "-"
                    ) : confirmingRevoke === tok.token_id ? (
                      <div className="bar-group">
                        <button
                          type="button"
                          className="btn"
                          autoFocus
                          onClick={() => setConfirmingRevoke(null)}
                        >
                          Keep
                        </button>
                        <button
                          type="button"
                          className="btn btn-danger"
                          onClick={() => void handleRevoke(tok.token_id)}
                        >
                          Revoke for good
                        </button>
                      </div>
                    ) : (
                      <button
                        type="button"
                        className="btn btn-danger"
                        aria-label={`Revoke token ${tok.token_prefix}`}
                        onClick={() => setConfirmingRevoke(tok.token_id)}
                      >
                        Revoke
                      </button>
                    )}
                    {revokeError?.id === tok.token_id ? (
                      <ErrorAlert error={revokeError.message} className="mt-sm" />
                    ) : null}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>

      <div className="panel">
        <div className="panel-head">
          <strong>Recent audit trail</strong>
        </div>
        <div className="table-wrap">
          <table className="std-table">
            <thead>
              <tr>
                <th>Time (UTC)</th>
                <th>Actor</th>
                <th>Action</th>
                <th>Target</th>
                <th>Outcome</th>
              </tr>
            </thead>
            <tbody>
              {(data?.audits ?? []).map((a) => (
                <tr key={a.audit_seq}>
                  <td className="mono muted">{a.occurred_at.slice(0, 19).replace("T", " ")}</td>
                  <td className="mono">{a.actor_handle}</td>
                  <td className="mono">{a.action}</td>
                  <td className="mono">{a.target_id ?? "-"}</td>
                  <td>
                    <span className="badge">{a.outcome}</span>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>
    </div>
  );
}
