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

async function requestJson<T>(url: string, init?: RequestInit): Promise<T> {
  const headers = new Headers(init?.headers);
  headers.set("Accept", "application/json");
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
  return (await resp.json()) as T;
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
  readonly hasError?: boolean;
  readonly limit?: number;
  readonly offset?: number;
}

export async function fetchSessions(
  q: SessionQuery,
  signal?: AbortSignal,
): Promise<ReadonlyArray<ListedSession>> {
  const params = new URLSearchParams({ family: "true" });
  if (q.kind) params.set("kind", q.kind);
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
