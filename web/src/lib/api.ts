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
