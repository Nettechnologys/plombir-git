// Plombir Git API Client — shared internals

import { ApiError } from './error';
import { getSshClonePort } from '#lib/stores/instance.svelte';

export { ApiError } from './error';

const configuredApiBase =
  typeof import.meta !== 'undefined'
    ? (import.meta as { env?: { VITE_API_BASE?: string } }).env?.VITE_API_BASE
    : undefined;
const configuredSshHost =
  typeof import.meta !== 'undefined'
    ? (import.meta as { env?: { VITE_SSH_HOST?: string } }).env?.VITE_SSH_HOST
    : undefined;
const configuredSshPort =
  typeof import.meta !== 'undefined'
    ? (import.meta as { env?: { VITE_SSH_PORT?: string } }).env?.VITE_SSH_PORT
    : undefined;

function normalizeApiBase(value?: string): string {
  if (!value) return '/api/v1';
  const trimmed = value.trim();
  if (!trimmed || trimmed === '/') return '/api/v1';
  return trimmed.endsWith('/') ? trimmed.slice(0, -1) : trimmed;
}

export const API_BASE = normalizeApiBase(configuredApiBase);

export function withApiBase(path: string): string {
  return `${API_BASE}${path.startsWith('/') ? path : `/${path}`}`;
}

export function withBackendBase(path: string): string {
  const backendBase = API_BASE.replace(/\/api\/v1$/, '');
  return `${backendBase}${path.startsWith('/') ? path : `/${path}`}`;
}

/**
 * The HTTP clone URL for a repository — always absolute in the browser.
 *
 * `withBackendBase` alone returns what the configured API base gives it, and
 * the default base is the relative `/api/v1`, so the clone box used to display
 * `/git/owner/repo`: correct as a fetch target, useless as the thing a user
 * copies into `git clone`. A relative base means "the backend is this origin",
 * so that is what the URL says here. A base configured as an absolute URL —
 * frontend and backend on different hosts — is still the authority and is used
 * verbatim, which is the case the repo-actions contract check guards.
 *
 * Server-side rendering has no origin to name; the relative form is returned
 * there and re-derived on hydration.
 */
export function buildHttpCloneUrl(owner: string, repo: string): string {
  const path = withBackendBase(`/git/${encodeURIComponent(owner)}/${encodeURIComponent(repo)}`);
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(path)) return path;
  if (typeof window === 'undefined') return path;
  return `${window.location.origin}${path}`;
}

function normalizeSshHost(host: string): string {
  if (host.includes(':') && !host.startsWith('[')) {
    return `[${host}]`;
  }
  return host;
}

export function buildSshCloneUrl(owner: string, repo: string, fallbackHost?: string): string {
  const host = (configuredSshHost || fallbackHost || '').trim();
  if (!host) return '';

  const port = String(getSshClonePort() || configuredSshPort || '2222').trim();
  const portPart = port ? `:${port}` : '';
  return `ssh://git@${normalizeSshHost(host)}${portPart}/${encodeURIComponent(owner)}/${encodeURIComponent(repo)}`;
}

let authToken = $state<string | null>(null);

/**
 * M-4: Returns the in-memory token if set (e.g., from login response for
 * WebSocket subprotocol). localStorage is no longer used for token storage.
 * Browser API calls rely on the HttpOnly cookie set by the backend.
 */
export function getToken(): string | null {
  if (typeof window === 'undefined') return null;
  // M-4: Clean up legacy localStorage tokens on first access
  const legacy = localStorage.getItem('plombir_git_token');
  if (legacy) {
    localStorage.removeItem('plombir_git_token');
  }
  return authToken;
}

/**
 * M-4: Sets the in-memory token. localStorage is no longer used.
 * The HttpOnly cookie is set by the backend and cannot be read by JS.
 */
export function setToken(token: string | null) {
  authToken = token;
  if (typeof window === 'undefined') return;
  // M-4: Clean up legacy localStorage tokens
  localStorage.removeItem('plombir_git_token');
}

/** Default request timeout: 30 seconds. */
const DEFAULT_TIMEOUT_MS = 30_000;

/**
 * The `reason` of a `403` whose session is fine but has to prove itself again:
 * the routes that mint keys, tokens, passkeys and SSO links, and the MFA
 * changes of an account without a password here, answer it to a session
 * outside its ten-minute sudo window.
 */
export const SUDO_REQUIRED = 'sudo_required';

/**
 * Asks the person to prove it is them, stores the re-issued session and
 * resolves `true`; resolves `false` when they cancel or leave for their SSO
 * provider. Registered by the one `SudoPrompt` in the root layout.
 */
export type SudoPrompt = () => Promise<boolean>;

let sudoPrompt: SudoPrompt | null = null;
let pendingSudo: Promise<boolean> | null = null;

export function setSudoPrompt(prompt: SudoPrompt | null): void {
  sudoPrompt = prompt;
}

/**
 * Run the registered prompt. Concurrent refusals share one prompt: two requests
 * refused in the same tick must not stack two dialogs.
 */
export function requestSudo(): Promise<boolean> {
  if (!sudoPrompt) return Promise.resolve(false);
  if (!pendingSudo) {
    pendingSudo = sudoPrompt().finally(() => {
      pendingSudo = null;
    });
  }
  return pendingSudo;
}

export function isSudoRequired(error: unknown): error is ApiError {
  return error instanceof ApiError && error.status === 403 && error.reason === SUDO_REQUIRED;
}

async function responseError(res: Response): Promise<ApiError> {
  const body: any = await res.json().catch(() => ({}));
  // Backend error envelope is { error: { code, message, request_id, reason? } }.
  // Keep the older/plain shapes readable, but never discard the HTTP status:
  // consumers need it to separate a real absence from a failed read.
  const detail = body?.error && typeof body.error === 'object' ? body.error : null;
  const message = detail?.message || body?.error || body?.message;
  // The addresses npm reads answer `{ error: message, code }`, unless the browser
  // says that it is one, which it does over HTTPS only.
  const code = detail ? detail.code : typeof body?.error === 'string' ? body.code : null;
  const requestId = typeof detail?.request_id === 'string'
    ? detail.request_id : diagnosticHeader(res, 'x-request-id');
  return new ApiError(
    typeof message === 'string' && message ? message : fallbackResponseMessage(res, requestId),
    res.status,
    typeof code === 'string' ? code : null,
    requestId,
    typeof detail?.reason === 'string' ? detail.reason : null,
  );
}

function diagnosticHeader(res: Response, name: string): string | null {
  const value = res.headers.get(name);
  // Bound the few diagnostic fields we display. Never copy all headers or an
  // HTML error body: an intermediary can include request credentials there.
  return value?.replace(/[^\x20-\x7e]/g, '').slice(0, 128).trim() || null;
}

function fallbackResponseMessage(res: Response, requestId: string | null): string {
  const fields = [
    ['content-type', diagnosticHeader(res, 'content-type')],
    ['server', diagnosticHeader(res, 'server')],
    ['request-id', requestId?.replace(/[^\x20-\x7e]/g, '').slice(0, 128)],
  ].filter(([, value]) => value).map(([name, value]) => `${name}: ${value}`);
  // Keep opaque refusals distinguishable from API errors in an ordinary
  // screenshot, even when opening DevTools changes a timing-dependent failure.
  return `HTTP ${res.status}${fields.length ? ` [${fields.join('; ')}]` : ''}`;
}

function forgetRevokedBearer(error: ApiError, token: string | null) {
  // A wrong sudo password is also a 401, but does not revoke the session.
  if (error.status === 401 && error.reason === 'session_revoked' && getToken() === token) {
    setToken(null);
  }
}

let identityConflictHandler: (() => Promise<void>) | null = null;
let pendingIdentityCheck: Promise<void> | null = null;

export function setIdentityConflictHandler(handler: (() => Promise<void>) | null): void {
  identityConflictHandler = handler;
}

async function reconcileIdentity(error: ApiError, token: string | null): Promise<void> {
  if (error.status !== 401 || error.reason !== 'identity_conflict' || !token
      || getToken() !== token || !identityConflictHandler) return;
  // Keep the conflicting bearer until the store has replaced the old UI:
  // other requests must keep failing closed while the cookie-only probe runs.
  // This is a read-only reconciliation, never a retry of the refused action.
  if (!pendingIdentityCheck) {
    pendingIdentityCheck = identityConflictHandler().finally(() => { pendingIdentityCheck = null; });
  }
  await pendingIdentityCheck;
}

/** `RequestInit` plus the knobs `request` reads itself. */
type RequestOptions = RequestInit & {
  /** Overrides {@link DEFAULT_TIMEOUT_MS}; `0` (`NO_TIMEOUT`) waits for the answer. */
  timeoutMs?: number;
  /** Logout can retry the ambient cookie after an explicit bearer is rejected. */
  omitBearer?: boolean;
  /** Set on the one retry a sudo step-up earns, so a second refusal is final. */
  sudoRetried?: boolean;
};

export async function request<T>(path: string, options: RequestOptions = {}): Promise<T> {
  const token = options.omitBearer ? null : getToken();
  const headers: Record<string, string> = {
    'Content-Type': 'application/json',
    ...(options.headers as Record<string, string> || {}),
  };
  if (token) {
    headers['Authorization'] = `Bearer ${token}`;
  }

  // M-3: Add timeout via AbortSignal to prevent indefinite hangs.
  // If the caller already provided a signal, respect it.
  const { timeoutMs = DEFAULT_TIMEOUT_MS, sudoRetried = false, omitBearer: _omitBearer, ...init } = options;
  let signal = init.signal;
  if (!signal && timeoutMs > 0) {
    signal = AbortSignal.timeout(timeoutMs);
  }

  const res = await fetch(withApiBase(path), { ...init, headers, signal, credentials: 'include' });

  if (!res.ok) {
    const error = await responseError(res);
    // Stop replaying a rejected bearer on login and public requests. A late
    // response from an older request must not erase a newly adopted session.
    forgetRevokedBearer(error, token);
    await reconcileIdentity(error, token);
    // A sudo refusal is a question, not an answer: ask once, then send the
    // same request again on the re-issued session. Once — a second refusal
    // means something other than the window and reaches the caller.
    if (!sudoRetried && isSudoRequired(error) && (await requestSudo())) {
      return request<T>(path, { ...options, sudoRetried: true });
    }
    throw error;
  }

  if (res.status === 204) {
    return undefined as T;
  }

  const text = await res.text();
  if (!text.trim()) {
    return undefined as T;
  }

  return JSON.parse(text) as T;
}

/**
 * Fetch a response body as bytes, for content the browser shows itself — an
 * LFS text file read through the raw route. Same cookie and timeout as
 * `request`, no JSON parsing.
 */
export async function requestBytes(path: string, options: { timeoutMs?: number } = {}): Promise<ArrayBuffer> {
  const token = getToken();
  const headers: Record<string, string> = {};
  if (token) {
    headers['Authorization'] = `Bearer ${token}`;
  }
  const timeoutMs = options.timeoutMs ?? DEFAULT_TIMEOUT_MS;
  const res = await fetch(withApiBase(path), {
    headers,
    signal: timeoutMs > 0 ? AbortSignal.timeout(timeoutMs) : undefined,
    credentials: 'include',
  });
  if (!res.ok) {
    const error = await responseError(res);
    forgetRevokedBearer(error, token);
    await reconcileIdentity(error, token);
    throw error;
  }
  return res.arrayBuffer();
}

function filenameFromContentDisposition(value: string | null): string | null {
  if (!value) return null;

  const encoded = value.match(/filename\*=UTF-8''([^;]+)/i);
  if (encoded?.[1]) {
    try {
      return decodeURIComponent(encoded[1]);
    } catch {
      return encoded[1];
    }
  }

  const quoted = value.match(/filename="([^"]+)"/i);
  if (quoted?.[1]) return quoted[1];

  const plain = value.match(/filename=([^;]+)/i);
  return plain?.[1]?.trim() || null;
}

export async function downloadApiFile(path: string, fallbackFilename: string): Promise<void> {
  const token = getToken();
  const headers: Record<string, string> = {};
  if (token) {
    headers['Authorization'] = `Bearer ${token}`;
  }

  // M-3: 5-minute timeout for file downloads (large artifacts).
  // M-4: credentials: 'include' sends the HttpOnly auth cookie.
  const res = await fetch(withApiBase(path), {
    headers,
    signal: AbortSignal.timeout(300_000),
    credentials: 'include',
  });
  if (!res.ok) {
    const error = await responseError(res);
    forgetRevokedBearer(error, token);
    await reconcileIdentity(error, token);
    throw error;
  }

  const blob = await res.blob();
  const filename = filenameFromContentDisposition(res.headers.get('content-disposition')) || fallbackFilename;
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  a.style.display = 'none';
  document.body.appendChild(a);
  a.click();
  a.remove();
  URL.revokeObjectURL(url);
}

export function qs(params: Record<string, string | number | boolean | undefined | null>): string {
  const parts = Object.entries(params)
    .filter(([, v]) => v !== undefined && v !== null && v !== '')
    .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(String(v))}`);
  return parts.length > 0 ? '?' + parts.join('&') : '';
}

// ── Pagination types ─────────────────────────────────
export interface PaginationMeta {
  page: number;
  per_page: number;
  total: number;
  total_pages: number;
  has_next: boolean;
  has_prev: boolean;
}

export interface PaginatedResponse<T> {
  data: T[];
  pagination: PaginationMeta;
}
