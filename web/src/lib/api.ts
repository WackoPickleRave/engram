import type {
  CalendarEventInput,
  CalendarEventResponse,
  CalendarEventsResponse,
  CalendarRunResponse,
  CalendarSubscriptionResponse,
  DialogueResetResponse,
  MemoryConsolidateResponse,
  ThinkingStep,
  ThreadMessageRecord,
  ThreadMessagesResponse,
  ThreadSearchResponse,
  ThreadsListResponse,
  TranscriptChoices,
  TranscriptEntry,
} from "@/types/engram";

export const ADMIN_TOKEN_KEY = "engram_admin_token";

export function getStoredToken(): string {
  try {
    return (sessionStorage.getItem(ADMIN_TOKEN_KEY) || "").trim();
  } catch {
    return "";
  }
}

export function setStoredToken(token: string): void {
  const clean = token.trim();
  try {
    if (clean) {
      sessionStorage.setItem(ADMIN_TOKEN_KEY, clean);
    } else {
      sessionStorage.removeItem(ADMIN_TOKEN_KEY);
    }
  } catch {
    // ignore storage errors
  }
}

export function isInitialDemoFromUrl(): boolean {
  try {
    const params = new URLSearchParams(window.location.search);
    return params.get("demo") === "degraded";
  } catch {
    return false;
  }
}

export function syncDemoToUrl(demoMode: boolean): void {
  try {
    const url = new URL(window.location.href);
    if (demoMode) {
      url.searchParams.set("demo", "degraded");
    } else {
      url.searchParams.delete("demo");
    }
    window.history.replaceState({}, "", url.toString());
  } catch {
    // ignore
  }
}

export function buildApiUrl(path: string, demoMode: boolean): string {
  if (!demoMode) return path;
  const sep = path.includes("?") ? "&" : "?";
  return `${path}${sep}demo=degraded`;
}

export function buildRequestHeaders(
  extra?: boolean | Record<string, string>,
  tokenOverride?: string
): Record<string, string> {
  const headers: Record<string, string> = {
    Accept: "application/json",
  };
  if (extra === true) {
    headers["Content-Type"] = "application/json";
  } else if (extra && typeof extra === "object") {
    Object.assign(headers, extra);
  }
  const token = tokenOverride !== undefined ? tokenOverride.trim() : getStoredToken();
  if (token) {
    headers["Authorization"] = `Bearer ${token}`;
  }
  return headers;
}

export interface ApiResult<T = unknown> {
  ok: boolean;
  status: number;
  unauthorized: boolean;
  data: T | null;
  error?: string;
}

export async function apiFetch<T = Record<string, unknown>>(
  path: string,
  options: {
    method?: string;
    body?: unknown;
    demoMode?: boolean;
    onUnauthorized?: () => void;
    maAuthException?: boolean;
    signal?: AbortSignal;
  } = {}
): Promise<ApiResult<T>> {
  const {
    method = "GET",
    body,
    demoMode = false,
    onUnauthorized,
    maAuthException = false,
    signal,
  } = options;

  const url = buildApiUrl(path, demoMode);
  const hasBody = body !== undefined;
  const headers = buildRequestHeaders(hasBody);

  const res = await fetch(url, {
    method,
    headers,
    body: hasBody ? JSON.stringify(body) : undefined,
    signal,
  });

  const contentType = res.headers.get("content-type") || "";
  let data: T | null = null;
  if (contentType.includes("application/json")) {
    try {
      data = (await res.json()) as T;
    } catch {
      data = null;
    }
  }

  let isUnauth = res.status === 401;
  if (isUnauth && maAuthException) {
    const errVal = (data as Record<string, unknown> | null)?.error;
    isUnauth = !contentType.includes("application/json") || errVal === "unauthorized";
  }

  if (isUnauth && onUnauthorized) {
    onUnauthorized();
  }

  const errObj = data as Record<string, unknown> | null;
  const errorMessage =
    typeof errObj?.error === "string"
      ? errObj.error
      : typeof errObj?.message === "string"
        ? errObj.message
        : !res.ok
          ? `HTTP ${res.status}`
          : undefined;

  return {
    ok: res.ok && !isUnauth,
    status: res.status,
    unauthorized: isUnauth,
    data,
    error: errorMessage,
  };
}

export function fetchThreads(options: {
  limit?: number;
  offset?: number;
  demoMode?: boolean;
  onUnauthorized?: () => void;
  signal?: AbortSignal;
} = {}): Promise<ApiResult<ThreadsListResponse>> {
  const params = new URLSearchParams();
  if (typeof options.limit === "number") params.set("limit", String(options.limit));
  if (typeof options.offset === "number" && options.offset > 0) {
    params.set("offset", String(options.offset));
  }
  const qs = params.toString();
  return apiFetch<ThreadsListResponse>(qs ? `/api/threads?${qs}` : "/api/threads", {
    demoMode: options.demoMode,
    onUnauthorized: options.onUnauthorized,
    signal: options.signal,
  });
}

export function fetchThreadMessages(
  threadId: string,
  options: {
    beforeSeq?: number;
    limit?: number;
    demoMode?: boolean;
    onUnauthorized?: () => void;
    signal?: AbortSignal;
  } = {}
): Promise<ApiResult<ThreadMessagesResponse>> {
  const params = new URLSearchParams();
  if (typeof options.beforeSeq === "number" && options.beforeSeq > 0) {
    params.set("before_seq", String(options.beforeSeq));
  }
  if (typeof options.limit === "number") params.set("limit", String(options.limit));
  const qs = params.toString();
  const base = `/api/threads/${encodeURIComponent(threadId)}/messages`;
  return apiFetch<ThreadMessagesResponse>(qs ? `${base}?${qs}` : base, {
    demoMode: options.demoMode,
    onUnauthorized: options.onUnauthorized,
    signal: options.signal,
  });
}

export function searchThreads(
  query: string,
  options: {
    limit?: number;
    demoMode?: boolean;
    onUnauthorized?: () => void;
    signal?: AbortSignal;
  } = {}
): Promise<ApiResult<ThreadSearchResponse>> {
  const params = new URLSearchParams({ q: query.trim() });
  if (typeof options.limit === "number") params.set("limit", String(options.limit));
  return apiFetch<ThreadSearchResponse>(`/api/threads/search?${params.toString()}`, {
    demoMode: options.demoMode,
    onUnauthorized: options.onUnauthorized,
    signal: options.signal,
  });
}

export function resetDialogueThread(options: {
  clearHandoff?: boolean;
  demoMode?: boolean;
  onUnauthorized?: () => void;
} = {}): Promise<ApiResult<DialogueResetResponse>> {
  return apiFetch<DialogueResetResponse>("/api/dialogue/reset", {
    method: "POST",
    body: { clear_handoff: options.clearHandoff ?? true },
    demoMode: options.demoMode,
    onUnauthorized: options.onUnauthorized,
  });
}

export function interruptDialogueTurn(options: {
  demoMode?: boolean;
  onUnauthorized?: () => void;
} = {}): Promise<ApiResult<{ ok?: boolean; interrupted?: boolean; error?: string }>> {
  return apiFetch<{ ok?: boolean; interrupted?: boolean; error?: string }>(
    "/api/dialogue/interrupt",
    {
      method: "POST",
      demoMode: options.demoMode,
      onUnauthorized: options.onUnauthorized,
    }
  );
}

export function consolidateMemoryNow(options: {
  demoMode?: boolean;
  onUnauthorized?: () => void;
} = {}): Promise<ApiResult<MemoryConsolidateResponse>> {
  return apiFetch<MemoryConsolidateResponse>("/api/memory/consolidate", {
    method: "POST",
    demoMode: options.demoMode,
    onUnauthorized: options.onUnauthorized,
  });
}

export function fetchCalendarEvents(options: {
  from?: string;
  to?: string;
  query?: string;
  demoMode?: boolean;
  onUnauthorized?: () => void;
  signal?: AbortSignal;
} = {}): Promise<ApiResult<CalendarEventsResponse>> {
  const params = new URLSearchParams();
  if (options.from?.trim()) params.set("from", options.from.trim());
  if (options.to?.trim()) params.set("to", options.to.trim());
  if (options.query?.trim()) params.set("query", options.query.trim());
  const qs = params.toString();
  return apiFetch<CalendarEventsResponse>(
    qs ? `/api/calendar/events?${qs}` : "/api/calendar/events",
    {
      demoMode: options.demoMode,
      onUnauthorized: options.onUnauthorized,
      signal: options.signal,
    }
  );
}

export function createCalendarEvent(
  payload: CalendarEventInput,
  options: { onUnauthorized?: () => void } = {}
): Promise<ApiResult<CalendarEventResponse>> {
  return apiFetch<CalendarEventResponse>("/api/calendar/events", {
    method: "POST",
    body: payload,
    onUnauthorized: options.onUnauthorized,
  });
}

export function updateCalendarEvent(
  id: string,
  payload: Partial<CalendarEventInput>,
  options: { onUnauthorized?: () => void } = {}
): Promise<ApiResult<CalendarEventResponse>> {
  return apiFetch<CalendarEventResponse>(
    `/api/calendar/events/${encodeURIComponent(id)}`,
    {
      method: "PATCH",
      body: payload,
      onUnauthorized: options.onUnauthorized,
    }
  );
}

export function deleteCalendarEvent(
  id: string,
  options: { onUnauthorized?: () => void } = {}
): Promise<ApiResult<{ ok: boolean; deleted?: boolean; id?: string; error?: string }>> {
  return apiFetch(`/api/calendar/events/${encodeURIComponent(id)}`, {
    method: "DELETE",
    onUnauthorized: options.onUnauthorized,
  });
}

export function runCalendarAiTask(
  id: string,
  options: { onUnauthorized?: () => void } = {}
): Promise<ApiResult<CalendarRunResponse>> {
  return apiFetch<CalendarRunResponse>(
    `/api/calendar/events/${encodeURIComponent(id)}/run`,
    {
      method: "POST",
      onUnauthorized: options.onUnauthorized,
    }
  );
}

export function fetchCalendarSubscription(
  options: { onUnauthorized?: () => void } = {}
): Promise<ApiResult<CalendarSubscriptionResponse>> {
  return apiFetch<CalendarSubscriptionResponse>("/api/calendar/subscription", {
    onUnauthorized: options.onUnauthorized,
  });
}

export function rotateCalendarSubscription(
  options: { onUnauthorized?: () => void } = {}
): Promise<ApiResult<CalendarSubscriptionResponse>> {
  return apiFetch<CalendarSubscriptionResponse>("/api/calendar/subscription/rotate", {
    method: "POST",
    onUnauthorized: options.onUnauthorized,
  });
}

export async function downloadCalendarIcs(
  options: { onUnauthorized?: () => void } = {}
): Promise<{ ok: boolean; error?: string }> {
  const headers = buildRequestHeaders({ Accept: "text/calendar" });
  const res = await fetch("/api/calendar/export.ics", { method: "GET", headers });
  if (res.status === 401) {
    options.onUnauthorized?.();
    return { ok: false, error: "unauthorized" };
  }
  if (!res.ok) {
    return { ok: false, error: `HTTP ${res.status}` };
  }
  const blob = await res.blob();
  const url = URL.createObjectURL(blob);
  try {
    const a = document.createElement("a");
    a.href = url;
    a.download = "engram-calendar.ics";
    document.body.appendChild(a);
    a.click();
    a.remove();
  } finally {
    URL.revokeObjectURL(url);
  }
  return { ok: true };
}

function safeParseJson<T>(raw?: string | null): T | undefined {
  if (!raw) return undefined;
  try {
    return JSON.parse(raw) as T;
  } catch {
    return undefined;
  }
}

export function dbMessageToTranscriptEntry(row: ThreadMessageRecord): TranscriptEntry {
  const latency = safeParseJson<{ total_ms?: number }>(row.latency_json);
  const choices = safeParseJson<TranscriptChoices>(row.choices_json);
  const taskRef = safeParseJson<TranscriptEntry["task_ref"]>(row.task_ref_json);
  const thinking: ThinkingStep[] = (row.tool_calls || []).map((tc) => ({
    id: tc.call_id || `tc-${tc.id}`,
    kind: tc.kind || "tool",
    label: tc.name,
    status: tc.status,
    duration_ms: typeof tc.duration_ms === "number" ? tc.duration_ms : undefined,
    started_at: tc.started_at_ms,
    finished_at: typeof tc.finished_at_ms === "number" ? tc.finished_at_ms : undefined,
    args_json: tc.args_json ?? null,
    result_preview: tc.result_preview ?? null,
  }));

  return {
    id: row.id,
    seq: row.seq,
    role: row.role,
    kind: row.kind && row.kind !== "message" ? row.kind : undefined,
    channel: row.channel ?? null,
    text: row.content,
    timestamp: new Date(row.created_at_ms).toISOString(),
    latency_ms: typeof latency?.total_ms === "number" ? latency.total_ms : undefined,
    turn_id: row.turn_id ?? undefined,
    interrupted: row.interrupted || undefined,
    reasoning_summary: row.reasoning_summary ?? undefined,
    thinking: thinking.length > 0 ? thinking : undefined,
    task_ref: taskRef,
    choices,
  };
}
