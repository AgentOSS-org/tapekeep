import {
  type StreamEvent,
  createSseParser,
  streamRetryDelayMs,
  streamUnsupported,
  toStreamEvent,
} from "./sse";

export type { StreamEvent } from "./sse";

export interface PrincipalInfo {
  readonly actor_handle: string;
  readonly role: string;
  readonly backend: string;
  readonly version: string;
  readonly can_manage: boolean;
}

export interface SessionSummary {
  readonly session_uid: string;
  readonly team_id: string;
  readonly actor_handle: string;
  readonly visibility: string;
  readonly harness: string;
  readonly external_session_id: string;
  readonly parent_session_uid: string | null;
  readonly title: string;
  readonly repo_slug: string | null;
  readonly git_branch: string | null;
  readonly primary_model: string | null;
  readonly started_at: string;
  readonly ended_at: string;
  readonly event_count: number;
  readonly tool_call_count: number;
  readonly error_count: number;
  readonly input_tokens: number;
  readonly output_tokens: number;
  readonly cache_read_tokens: number;
  readonly cache_write_tokens: number;
  readonly reasoning_tokens: number;
  readonly redactor_version: string;
  readonly signals?: ReadonlyArray<SessionSignalBadge>;
  readonly avg_score?: number | null;
  readonly duration_ms?: number | null;
  readonly cost_usd?: number | null;
  readonly cost_estimated?: boolean;
}

export interface SessionSignalBadge {
  readonly signal_id: string;
  readonly name: string;
  readonly severity: string;
  readonly count: number;
}

export interface SessionName {
  readonly session_uid: string;
  readonly title: string;
  readonly sub_agent: boolean;
}

export interface ListedSession extends SessionSummary {
  readonly sub_agents: number;
  readonly sub_agent_errors: number;
  readonly parents: ReadonlyArray<SessionName>;
  readonly started_by_event: string | null;
}

export interface SessionFamily {
  readonly parents: ReadonlyArray<SessionName>;
  readonly sub_agents: ReadonlyArray<ListedSession>;
}

export interface StoredEvent {
  readonly event_uid: string;
  readonly session_uid: string;
  readonly seq_num: number;
  readonly parent_event_uid: string | null;
  readonly event_kind: string;
  readonly role: string | null;
  readonly model: string | null;
  readonly occurred_at: string;
  readonly text_body: string;
  readonly redaction_count: number;
  readonly raw_verbatim_json: string | null;
  readonly tool_name: string | null;
  readonly tool_status: string | null;
  readonly error_summary: string | null;
  readonly duration_ms?: number | null;
  readonly ttft_ms?: number | null;
  readonly cost_usd?: number | null;
  readonly cost_estimated?: boolean;
  readonly span_kind?: string | null;
}

export interface SessionDetail {
  readonly session: SessionSummary;
  readonly events: ReadonlyArray<StoredEvent>;
  readonly files_touched: ReadonlyArray<readonly [string, string]>;
}

export interface FailureAggregate {
  readonly harness: string;
  readonly tool_name: string;
  readonly error_fingerprint: string;
  readonly sample_summary: string;
  readonly occurrences: number;
  readonly last_seen_at: string;
}

export interface ArchiveStats {
  readonly session_count: number;
  readonly event_count: number;
  readonly tool_call_count: number;
  readonly error_count: number;
  readonly total_input_tokens: number;
  readonly total_output_tokens: number;
  readonly total_cache_read_tokens: number;
  readonly total_raw_compressed_bytes: number;
  readonly total_raw_uncompressed_bytes: number;
  readonly by_harness: ReadonlyArray<readonly [string, number]>;
}

export interface OperatorRecord {
  readonly operator_id: string;
  readonly handle: string;
  readonly role: string;
  readonly disabled_at: string | null;
  readonly created_at: string;
}

export interface TokenRecord {
  readonly token_id: string;
  readonly token_prefix: string;
  readonly actor_handle: string;
  readonly scope: string;
  readonly created_at: string;
  readonly revoked_at: string | null;
  readonly last_used_at: string | null;
}

export interface AuditEntry {
  readonly audit_seq: number;
  readonly occurred_at: string;
  readonly actor_handle: string;
  readonly action: string;
  readonly target_type: string | null;
  readonly target_id: string | null;
  readonly outcome: string;
}

export interface AdminOverview {
  readonly operators: ReadonlyArray<OperatorRecord>;
  readonly tokens: ReadonlyArray<TokenRecord>;
  readonly audits: ReadonlyArray<AuditEntry>;
}

export interface MintedTokenResponse {
  readonly token_id: string;
  readonly scope: string;
  readonly plaintext: string;
}

interface ErrorEnvelope {
  readonly error?: {
    readonly code?: string;
    readonly message?: string;
    readonly hint?: string;
  };
}

export class ApiClientError extends Error {
  readonly status: number;
  readonly code: string;
  readonly hint: string;

  constructor(status: number, code: string, message: string, hint: string) {
    super(message);
    this.status = status;
    this.code = code;
    this.hint = hint;
  }
}

export const UNREACHABLE = "E_UNREACHABLE";

export function isUnreachable(err: unknown): boolean {
  return err instanceof ApiClientError && err.code === UNREACHABLE;
}

export function isAbort(err: unknown): boolean {
  return err instanceof DOMException && err.name === "AbortError";
}

// why: a tapekeepd from before the observability API answers 404 for all of it, and that is not a failure to show in red
export function isUnsupported(err: unknown): boolean {
  return err instanceof ApiClientError && (err.status === 404 || err.status === 405 || err.status === 501);
}

let onSignInExpired: () => void = () => {};

export function setSignInExpiredHandler(handler: () => void): void {
  onSignInExpired = handler;
}

async function reachServer(url: string, init: RequestInit): Promise<Response> {
  try {
    return await fetch(url, init);
  } catch (err) {
    if (isAbort(err)) throw err;
    throw new ApiClientError(
      0,
      UNREACHABLE,
      "Can't reach the Tapekeep server. Check that tapekeepd is running and that you are connected to its network.",
      "",
    );
  }
}

async function request(url: string, init?: RequestInit): Promise<Response> {
  const headers = new Headers(init?.headers);
  if (!headers.has("Accept")) headers.set("Accept", "application/json");
  headers.set("X-Tapekeep-Protocol", "1");
  const resp = await reachServer(url, {
    ...init,
    credentials: "same-origin",
    headers,
  });
  if (!resp.ok) {
    const body = (await resp.json().catch(() => ({}))) as ErrorEnvelope;
    if (resp.status === 401) onSignInExpired();
    throw new ApiClientError(
      resp.status,
      body.error?.code ?? `HTTP_${resp.status}`,
      body.error?.message ?? `Request failed (HTTP ${resp.status})`,
      body.error?.hint ?? "",
    );
  }
  return resp;
}

async function requestJson<T>(url: string, init?: RequestInit): Promise<T> {
  const resp = await request(url, init);
  return (await resp.json()) as T;
}

function exportFilename(href: string, disposition: string | null): string {
  const match = disposition?.match(/(?:^|;)\s*filename\s*=\s*(?:"([^"]+)"|([^;]+))/i);
  const filename = (match?.[1] ?? match?.[2])?.trim();
  if (filename && !/[\\/]/.test(filename) && filename !== "." && filename !== "..") return filename;
  const format = new URLSearchParams(href.split("?")[1]).get("format");
  switch (format) {
    case "parquet": return "tapekeep-traces.parquet";
    case "raw-bundle": return "tapekeep-raw-bundle.tar.zst";
    case "eval-cases": return "tapekeep-eval-cases.jsonl";
    default: return "tapekeep-traces.jsonl";
  }
}

export async function fetchExport(href: string): Promise<{ filename: string; blob: Blob }> {
  const resp = await request(href, { headers: { Accept: "*/*" } });
  return {
    filename: exportFilename(href, resp.headers.get("Content-Disposition")),
    blob: await resp.blob(),
  };
}

export interface DeveloperStatus {
  readonly actor_handle: string;
  readonly state: "recording" | "stopped" | "offline" | "never";
  readonly last_seen_at: string | null;
  readonly last_upload_at: string | null;
  readonly active_collectors: number;
  readonly is_self: boolean;
}

export interface CollectorStatus {
  readonly server_time: string;
  readonly stale_after_secs: number;
  readonly self_handle: string;
  readonly developers: ReadonlyArray<DeveloperStatus>;
}

export function fetchCollectorStatus(signal?: AbortSignal): Promise<CollectorStatus> {
  return requestJson<CollectorStatus>("/v1/collectors/status", withSignal(signal));
}

export function fetchMe(): Promise<PrincipalInfo> {
  return requestJson<PrincipalInfo>("/v1/me");
}

export async function loginWithPassword(handle: string, password: string): Promise<void> {
  const body = new URLSearchParams({ handle, password });
  const resp = await reachServer("/login", {
    method: "POST",
    credentials: "same-origin",
    headers: {
      "Content-Type": "application/x-www-form-urlencoded",
      Accept: "application/json",
    },
    body: body.toString(),
  });
  if (!resp.ok) {
    const data = (await resp.json().catch(() => ({}))) as ErrorEnvelope;
    throw new ApiClientError(
      resp.status,
      data.error?.code ?? "E_AUTH_REQUIRED",
      data.error?.message ?? "Invalid handle or password.",
      data.error?.hint ?? "Check credentials or run `tapekeepd reset-password` over SSH.",
    );
  }
}

export async function logoutSession(): Promise<void> {
  const resp = await reachServer("/logout", {
    method: "POST",
    credentials: "same-origin",
    headers: { Accept: "application/json" },
  });
  if (!resp.ok) {
    throw new ApiClientError(
      resp.status,
      `HTTP_${resp.status}`,
      `Sign out failed (HTTP ${resp.status}). You are still signed in.`,
      "",
    );
  }
}

export interface KindCounts {
  readonly total: number;
  readonly with_errors: number;
  readonly by_actor: ReadonlyArray<readonly [string, number]>;
  readonly by_harness: ReadonlyArray<readonly [string, number]>;
  readonly by_repo: ReadonlyArray<readonly [string, number]>;
}

export interface SessionCounts {
  readonly main: KindCounts;
  readonly sub_agents: KindCounts;
}

export type SessionKind = "any" | "main" | "subagents";

export interface SessionQuery {
  readonly kind?: SessionKind;
  readonly query?: string;
  readonly harness?: string;
  readonly repo?: string;
  readonly actor?: string;
  readonly signal?: string;
  readonly hasError?: boolean;
  readonly limit?: number;
  readonly offset?: number;
}

export async function fetchSessions(
  q: SessionQuery,
  signal?: AbortSignal,
): Promise<ReadonlyArray<ListedSession>> {
  const params = new URLSearchParams({ family: "true", enrich: "true" });
  if (q.kind) params.set("kind", q.kind);
  if (q.signal) params.set("signal", q.signal);
  if (q.query) params.set("q", q.query);
  if (q.harness) params.set("harness", q.harness);
  if (q.repo) params.set("repo", q.repo);
  if (q.actor) params.set("actor", q.actor);
  if (q.hasError) params.set("has_error", "true");
  params.set("limit", String(q.limit ?? 50));
  if (q.offset) params.set("offset", String(q.offset));
  const data = await requestJson<
    { readonly sessions?: ReadonlyArray<ListedSession> } | ReadonlyArray<ListedSession>
  >(`/v1/sessions?${params.toString()}`, signal ? { signal } : undefined);
  if (Array.isArray(data)) {
    return data as ReadonlyArray<ListedSession>;
  }
  return "sessions" in data && data.sessions ? data.sessions : [];
}

export function fetchFamily(uid: string): Promise<SessionFamily> {
  return requestJson<SessionFamily>(`/v1/sessions/${encodeURIComponent(uid)}/family`);
}

const EVENTS_PER_REQUEST = 2500;

export async function fetchSessionDetail(uid: string): Promise<SessionDetail> {
  const path = `/v1/sessions/${encodeURIComponent(uid)}?raw=true&limit=${EVENTS_PER_REQUEST}`;
  const first = await requestJson<SessionDetail>(path);
  const events = [...first.events];
  let lastCount = events.length;
  while (lastCount === EVENTS_PER_REQUEST) {
    const after = encodeURIComponent(events.at(-1)?.event_uid ?? "");
    const page = await requestJson<SessionDetail>(`${path}&offset=${events.length}&after=${after}`);
    for (const ev of page.events) events.push(ev);
    lastCount = page.events.length;
  }
  return { ...first, events };
}

export async function fetchFailures(limit = 50): Promise<ReadonlyArray<FailureAggregate>> {
  const data = await requestJson<
    { readonly failures?: ReadonlyArray<FailureAggregate> } | ReadonlyArray<FailureAggregate>
  >(`/v1/failures?limit=${limit}`);
  if (Array.isArray(data)) {
    return data as ReadonlyArray<FailureAggregate>;
  }
  return "failures" in data && data.failures ? data.failures : [];
}

export function fetchSessionCounts(query: string, signal?: AbortSignal): Promise<SessionCounts> {
  const q = query.trim() ? `?${new URLSearchParams({ q: query.trim() })}` : "";
  return requestJson<SessionCounts>(`/v1/session-counts${q}`, signal ? { signal } : undefined);
}

export function fetchStats(): Promise<ArchiveStats> {
  return requestJson<ArchiveStats>("/v1/stats");
}

export function fetchAdminOverview(): Promise<AdminOverview> {
  return requestJson<AdminOverview>("/v1/admin/overview");
}

export function mintAdminToken(actorHandle: string, scope: string): Promise<MintedTokenResponse> {
  return requestJson<MintedTokenResponse>("/v1/admin/tokens", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ actor_handle: actorHandle, scope }),
  });
}

export async function revokeAdminToken(tokenId: string): Promise<void> {
  await requestJson<{ readonly ok: boolean }>(
    `/v1/admin/tokens/${encodeURIComponent(tokenId)}/revoke`,
    { method: "POST" },
  );
}

function listIn<T>(data: unknown, key: string): ReadonlyArray<T> {
  if (Array.isArray(data)) return data as ReadonlyArray<T>;
  const inner = typeof data === "object" && data !== null ? (data as Record<string, unknown>)[key] : null;
  return Array.isArray(inner) ? (inner as ReadonlyArray<T>) : [];
}

function sendJson(method: "POST" | "PATCH", body: unknown): RequestInit {
  return {
    method,
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  };
}

function withSignal(signal: AbortSignal | undefined, init: RequestInit = {}): RequestInit {
  return signal ? { ...init, signal } : init;
}

export type ScoreSource = "human" | "eval" | "api";

export interface ScoreRecord {
  readonly score_uid: string;
  readonly session_uid: string;
  readonly event_uid: string | null;
  readonly name: string;
  readonly value_num: number | null;
  readonly label: string | null;
  readonly source: string;
  readonly comment: string | null;
  readonly actor_handle: string;
  readonly created_at: string;
}

export interface NewScore {
  readonly session_uid: string;
  readonly event_uid: string | null;
  readonly name: string;
  readonly value_num: number | null;
  readonly label: string | null;
  readonly source: ScoreSource;
  readonly comment: string | null;
}

export async function fetchSessionScores(
  uid: string,
  signal?: AbortSignal,
): Promise<ReadonlyArray<ScoreRecord>> {
  const data = await requestJson<unknown>(
    `/v1/sessions/${encodeURIComponent(uid)}/scores`,
    withSignal(signal),
  );
  return listIn<ScoreRecord>(data, "scores");
}

export function createScore(score: NewScore): Promise<ScoreRecord> {
  return requestJson<ScoreRecord>("/v1/scores", sendJson("POST", score));
}

export async function deleteScore(scoreUid: string): Promise<void> {
  await requestJson<unknown>(`/v1/scores/${encodeURIComponent(scoreUid)}`, { method: "DELETE" });
}

export type SignalMode = "deterministic" | "llm";
export type SignalSeverity = "high" | "medium" | "info";

export interface SignalRule {
  readonly signal_id: string;
  readonly name: string;
  readonly description: string;
  readonly mode: string;
  readonly rule_json: unknown;
  readonly severity: string;
  readonly enabled: boolean;
  readonly webhook_url: string | null;
  readonly hits_24h: number;
  readonly hits_7d: number;
  readonly daily_7d: ReadonlyArray<number>;
  readonly created_at: string;
  readonly updated_at: string;
}

export interface NewSignal {
  readonly name: string;
  readonly description: string;
  readonly mode: SignalMode;
  readonly rule_json: unknown;
  readonly severity: SignalSeverity;
  readonly enabled: boolean;
  readonly webhook_url: string | null;
}

export interface SignalPatch {
  readonly enabled?: boolean;
  readonly description?: string;
  readonly severity?: SignalSeverity;
  readonly rule_json?: unknown;
  readonly webhook_url?: string | null;
}

export interface SignalHit {
  readonly hit_uid: string;
  readonly signal_id: string;
  readonly signal_name: string;
  readonly severity: string;
  readonly session_uid: string;
  readonly event_uid: string | null;
  readonly reason: string;
  readonly detail_json: unknown;
  readonly created_at: string;
}

export interface SignalTestMatch {
  readonly session_uid: string;
  readonly title: string;
  readonly reason: string;
}

export interface SignalTestResult {
  readonly signal_id: string;
  readonly sessions_scanned: number;
  readonly matched_count: number;
  readonly matches: ReadonlyArray<SignalTestMatch>;
}

// why: a server that leaves out the counters must not break the cards that draw them
function wholeRule(rule: SignalRule): SignalRule {
  return {
    ...rule,
    description: rule.description ?? "",
    hits_24h: rule.hits_24h ?? 0,
    hits_7d: rule.hits_7d ?? 0,
    daily_7d: Array.isArray(rule.daily_7d) ? rule.daily_7d : [],
  };
}

export async function fetchSignals(signal?: AbortSignal): Promise<ReadonlyArray<SignalRule>> {
  const data = await requestJson<unknown>("/v1/signals", withSignal(signal));
  return listIn<SignalRule>(data, "signals").map(wholeRule);
}

export async function createSignal(rule: NewSignal): Promise<SignalRule> {
  return wholeRule(await requestJson<SignalRule>("/v1/signals", sendJson("POST", rule)));
}

export async function updateSignal(signalId: string, patch: SignalPatch): Promise<SignalRule> {
  return wholeRule(
    await requestJson<SignalRule>(
      `/v1/signals/${encodeURIComponent(signalId)}`,
      sendJson("PATCH", patch),
    ),
  );
}

export async function deleteSignal(signalId: string): Promise<void> {
  await requestJson<unknown>(`/v1/signals/${encodeURIComponent(signalId)}`, { method: "DELETE" });
}

export interface BackfillOptions {
  readonly rule_id?: string;
  readonly limit?: number;
  readonly include_costs?: boolean;
}

export interface BackfillResult {
  readonly sessions_scanned: number;
  readonly rules_evaluated: number;
  readonly hits_added: number;
  readonly costs_estimated: number;
  readonly prices_as_of: string;
}

export function backfillSignals(options: BackfillOptions = {}): Promise<BackfillResult> {
  return requestJson<BackfillResult>("/v1/signals/backfill", sendJson("POST", options));
}

export interface SignalHitQuery {
  readonly signal?: string;
  readonly session?: string;
  readonly limit?: number;
}

export async function fetchSignalHits(
  q: SignalHitQuery,
  signal?: AbortSignal,
): Promise<ReadonlyArray<SignalHit>> {
  const params = new URLSearchParams();
  if (q.signal) params.set("signal", q.signal);
  if (q.session) params.set("session", q.session);
  params.set("limit", String(q.limit ?? 50));
  const data = await requestJson<unknown>(`/v1/signals/hits?${params.toString()}`, withSignal(signal));
  return listIn<SignalHit>(data, "hits");
}

export function testSignal(signalId: string): Promise<SignalTestResult> {
  return requestJson<SignalTestResult>(`/v1/signals/${encodeURIComponent(signalId)}/test`, {
    method: "POST",
  });
}

export interface DatasetSummary {
  readonly dataset_id: string;
  readonly name: string;
  readonly description: string;
  readonly item_count: number;
  readonly run_count: number;
  readonly latest_pass_rate: number | null;
  readonly created_at: string;
}

export interface DatasetItem {
  readonly item_uid: string;
  readonly dataset_id: string;
  readonly source_session_uid: string | null;
  readonly source_event_uid: string | null;
  readonly title: string;
  readonly input_json: unknown;
  readonly expected_json: unknown;
  readonly metadata_json: unknown;
  readonly created_at: string;
}

export interface NewDatasetItem {
  readonly source_session_uid?: string;
  readonly source_event_uid?: string;
  readonly title?: string;
  readonly input_json?: unknown;
  readonly expected_json?: unknown;
  readonly metadata_json?: unknown;
}

export async function fetchDatasets(signal?: AbortSignal): Promise<ReadonlyArray<DatasetSummary>> {
  const data = await requestJson<unknown>("/v1/datasets", withSignal(signal));
  return listIn<DatasetSummary>(data, "datasets");
}

export function createDataset(name: string, description: string): Promise<DatasetSummary> {
  return requestJson<DatasetSummary>("/v1/datasets", sendJson("POST", { name, description }));
}

export const DATASET_ITEMS_PER_REQUEST = 200;

// why: the server sends a dataset's cases in order of item_uid, a page at a time, and after names the last one already read
export async function fetchDatasetItems(
  dataset: string,
  after: string | null,
  signal?: AbortSignal,
): Promise<ReadonlyArray<DatasetItem>> {
  const params = new URLSearchParams({ limit: String(DATASET_ITEMS_PER_REQUEST) });
  if (after) params.set("after", after);
  const data = await requestJson<unknown>(
    `/v1/datasets/${encodeURIComponent(dataset)}/items?${params.toString()}`,
    withSignal(signal),
  );
  return listIn<DatasetItem>(data, "items");
}

export function addDatasetItem(dataset: string, item: NewDatasetItem): Promise<DatasetItem> {
  return requestJson<DatasetItem>(
    `/v1/datasets/${encodeURIComponent(dataset)}/items`,
    sendJson("POST", item),
  );
}

export async function deleteDatasetItem(dataset: string, itemUid: string): Promise<void> {
  await requestJson<unknown>(
    `/v1/datasets/${encodeURIComponent(dataset)}/items/${encodeURIComponent(itemUid)}`,
    { method: "DELETE" },
  );
}

export interface EvalRunSummary {
  readonly run_uid: string;
  readonly dataset_id: string;
  readonly dataset_name: string;
  readonly name: string;
  readonly git_sha: string | null;
  readonly model: string | null;
  readonly baseline_run_uid: string | null;
  readonly total_cases: number;
  readonly passed_cases: number;
  readonly pass_rate: number | null;
  readonly p95_ms: number | null;
  readonly total_cost_usd: number | null;
  readonly created_at: string;
}

export interface EvalCaseResult {
  readonly item_uid: string;
  readonly output_json: unknown;
  readonly passed: boolean;
  readonly score_num: number | null;
  readonly latency_ms: number | null;
  readonly cost_usd: number | null;
  readonly error_text: string | null;
  readonly title?: string | null;
}

export interface EvalRunDetail {
  readonly run: EvalRunSummary;
  readonly results: ReadonlyArray<EvalCaseResult>;
}

export interface EvalCompareCase {
  readonly item_uid: string;
  readonly title: string;
  readonly source_session_uid: string | null;
  readonly input_json: unknown;
  readonly expected_json: unknown;
  readonly baseline: EvalCaseResult | null;
  readonly candidate: EvalCaseResult | null;
  readonly status: string;
}

export interface EvalCompare {
  readonly baseline: EvalRunSummary;
  readonly candidate: EvalRunSummary;
  readonly pass_rate_delta: number | null;
  readonly p95_ms_delta: number | null;
  readonly cost_usd_delta: number | null;
  readonly cases: ReadonlyArray<EvalCompareCase>;
}

export interface EvalRunQuery {
  readonly dataset?: string;
  readonly limit?: number;
}

export async function fetchEvalRuns(
  q: EvalRunQuery = {},
  signal?: AbortSignal,
): Promise<ReadonlyArray<EvalRunSummary>> {
  const params = new URLSearchParams();
  if (q.dataset) params.set("dataset", q.dataset);
  params.set("limit", String(q.limit ?? 50));
  const data = await requestJson<unknown>(`/v1/evals/runs?${params.toString()}`, withSignal(signal));
  return listIn<EvalRunSummary>(data, "runs");
}

export async function fetchEvalRun(runUid: string, signal?: AbortSignal): Promise<EvalRunDetail> {
  const detail = await requestJson<EvalRunDetail>(
    `/v1/evals/runs/${encodeURIComponent(runUid)}`,
    withSignal(signal),
  );
  return { ...detail, results: detail.results ?? [] };
}

export async function compareEvalRuns(
  baseline: string,
  candidate: string,
  signal?: AbortSignal,
): Promise<EvalCompare> {
  const params = new URLSearchParams({ baseline, candidate });
  const cmp = await requestJson<EvalCompare>(
    `/v1/evals/compare?${params.toString()}`,
    withSignal(signal),
  );
  return { ...cmp, cases: cmp.cases ?? [] };
}

export interface SqlResult {
  readonly columns: ReadonlyArray<string>;
  readonly rows: ReadonlyArray<ReadonlyArray<unknown>>;
  readonly row_count: number;
  readonly truncated: boolean;
  readonly elapsed_ms: number;
  readonly backend: string;
}

export async function runSqlQuery(sql: string, limit = 200, signal?: AbortSignal): Promise<SqlResult> {
  const result = await requestJson<SqlResult>(
    "/v1/sql",
    withSignal(signal, sendJson("POST", { sql, limit })),
  );
  const rows = result.rows ?? [];
  return { ...result, columns: result.columns ?? [], rows, row_count: result.row_count ?? rows.length };
}

export type LiveTailStatus = "connecting" | "live" | "reconnecting" | "unsupported" | "closed";

export interface LiveTailHandlers {
  readonly onEvent: (event: StreamEvent) => void;
  readonly onStatus: (status: LiveTailStatus) => void;
}

export interface LiveTail {
  readonly close: () => void;
}

// why: the server sends a keepalive every 15 seconds, so three missed ones mean the connection is dead and nobody said so
const STREAM_SILENCE_MS = 45000;

// why: fetch and not EventSource, which can neither send the protocol header nor tell a 404 from a dropped network
export function openLiveTail(handlers: LiveTailHandlers): LiveTail {
  let closed = false;
  let attempt = 0;
  let retryTimer = 0;
  let silenceTimer = 0;
  let request: AbortController | null = null;

  const listen = async (): Promise<"retry" | "stop"> => {
    const ctl = new AbortController();
    request = ctl;
    const heard = () => {
      window.clearTimeout(silenceTimer);
      silenceTimer = window.setTimeout(() => ctl.abort(), STREAM_SILENCE_MS);
    };
    heard();
    const resp = await fetch("/v1/stream", {
      credentials: "same-origin",
      cache: "no-store",
      headers: { Accept: "text/event-stream", "X-Tapekeep-Protocol": "1" },
      signal: ctl.signal,
    });
    if (resp.status === 401) {
      onSignInExpired();
      handlers.onStatus("closed");
      return "stop";
    }
    if (streamUnsupported(resp.status, resp.headers.get("content-type"))) {
      void resp.body?.cancel().catch(() => undefined);
      handlers.onStatus("unsupported");
      return "stop";
    }
    if (!resp.ok || !resp.body) return "retry";
    attempt = 0;
    handlers.onStatus("live");
    const reader = resp.body.getReader();
    const decoder = new TextDecoder();
    const parser = createSseParser();
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return "retry";
      heard();
      for (const message of parser.push(decoder.decode(value, { stream: true }))) {
        const event = toStreamEvent(message);
        if (event) handlers.onEvent(event);
      }
    }
  };

  const run = () => {
    if (closed) return;
    handlers.onStatus(attempt === 0 ? "connecting" : "reconnecting");
    void listen()
      .catch((): "retry" => "retry")
      .then((next) => {
        window.clearTimeout(silenceTimer);
        if (closed || next === "stop") return;
        attempt += 1;
        handlers.onStatus("reconnecting");
        retryTimer = window.setTimeout(run, streamRetryDelayMs(attempt));
      });
  };
  run();

  return {
    close() {
      closed = true;
      window.clearTimeout(retryTimer);
      window.clearTimeout(silenceTimer);
      request?.abort();
    },
  };
}

export interface SignalProposal extends Pick<
  NewSignal,
  "name" | "description" | "mode" | "rule_json" | "severity"
> {
  readonly proposal_id: string;
  readonly rationale: string;
  readonly sample_session_uids: readonly string[];
  readonly preview_matched_count: number;
  readonly preview_scanned_count: number;
  readonly proposed_by_actor: string;
  readonly proposed_by_source: string;
}

export function previewSignal(rule_json: unknown, signal?: AbortSignal) {
  return requestJson<Omit<SignalTestResult, "signal_id">>(
    "/v1/signals/preview",
    withSignal(signal, sendJson("POST", { mode: "deterministic", rule_json, limit: 200 })),
  );
}

export async function pendingProposals(signal: AbortSignal) {
  const data = await requestJson<{ proposals: SignalProposal[] }>(
    "/v1/signals/proposals?status=pending",
    withSignal(signal),
  );
  return data.proposals;
}

export async function approveProposal(id: string, overrides: Partial<Omit<NewSignal, "mode">> = {}) {
  const result = await requestJson<{ signal: SignalRule }>(
    `/v1/signals/proposals/${encodeURIComponent(id)}/approve`,
    sendJson("POST", overrides),
  );
  return wholeRule(result.signal);
}

export async function dismissProposal(id: string, note: string) {
  await requestJson(
    `/v1/signals/proposals/${encodeURIComponent(id)}/dismiss`,
    sendJson("POST", note.trim() ? { review_note: note.trim() } : {}),
  );
}
