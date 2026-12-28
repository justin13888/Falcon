// Browser sign-in, two ways (adr/0005, adr/0103), which end alike: the server
// sets the HttpOnly SameSite=Strict `falcon_session` cookie and the browser
// sends it itself, so no secret is ever readable from JavaScript. Every
// non-GET request adds the `X-Falcon-CSRF` header the server demands of
// cookie callers.
//
// 1. Local accounts: a username/password form posts to `POST /api/auth/login`.
//    A server with no account yet answers `GET /api/setup` with
//    `required: true`, and the UI shows the first-run setup screen instead.
// 2. The identity provider, where the server is its client: the browser goes
//    to `GET /api/auth/oidc/login` and is sent back to the app, signed in or
//    with `sign_in_error` in the address.

import { writable, type Readable } from "svelte/store";
import type { FalconUiConfig } from "./config";

export type AuthPhase =
  | "disabled" // dev-noauth: requests go out unauthenticated
  | "setup" // no account exists yet: first-run setup creates the first admin
  | "unauthenticated" // needs an interactive login
  | "pending" // session probe in flight
  | "authenticated"
  | "error";

export interface AuthSnapshot {
  phase: AuthPhase;
  /**
   * Human-readable detail for the error phase, or the reason first-run setup
   * or the identity provider ended on the login form instead of signed in.
   */
  detail?: string;
  /** Username, for the header chip. */
  who?: string;
}

const store = writable<AuthSnapshot>({ phase: "pending" });
/** Reactive auth state for the UI. */
export const auth: Readable<AuthSnapshot> = { subscribe: store.subscribe };

let cfg: FalconUiConfig | null = null;

/** The header an unsafe cookie-authenticated request must carry (adr/0103). */
export const CSRF_HEADER = "X-Falcon-CSRF";

/**
 * Headers for a same-origin API request. Any method but GET, HEAD and
 * OPTIONS carries `X-Falcon-CSRF`, which a cross-site form cannot send and
 * the server requires alongside the session cookie; its value is not
 * checked.
 */
export function apiHeaders(method: string, json: boolean): Record<string, string> {
  const headers: Record<string, string> = {};
  if (json) headers["content-type"] = "application/json";
  if (!["GET", "HEAD", "OPTIONS"].includes(method.toUpperCase())) headers[CSRF_HEADER] = "1";
  return headers;
}

/** A same-origin request to the REST API, cookie and CSRF header included. */
export function apiFetch(method: string, path: string, body?: unknown): Promise<Response> {
  return fetch(path, {
    method,
    credentials: "same-origin",
    headers: apiHeaders(method, body !== undefined),
    ...(body !== undefined ? { body: JSON.stringify(body) } : {}),
  });
}

/** The fields of an RFC 9457 problem body the UI reads. */
export interface Problem {
  title?: string;
  detail?: string;
}

/**
 * The sentence a sign-in or setup form shows for a failed response. A 429
 * names the wait from `Retry-After`; anything else shows the problem's
 * `detail` (the server keeps a failed sign-in uniform, so this never says
 * which credential was wrong), falling back to its title and the status.
 */
export function failureMessage(
  status: number,
  problem: Problem | null,
  retryAfter: string | null,
): string {
  if (status === 429) {
    const secs = retryAfter !== null ? Number.parseInt(retryAfter, 10) : Number.NaN;
    return Number.isFinite(secs) && secs > 0
      ? `Too many failed attempts; try again in ${secs} s.`
      : "Too many failed attempts; try again later.";
  }
  return problem?.detail || problem?.title || `Request failed (HTTP ${status}).`;
}

async function failureOf(resp: Response): Promise<string> {
  let problem: Problem | null = null;
  try {
    problem = (await resp.json()) as Problem;
  } catch {
    // Not a problem body (a proxy's error page): status alone.
  }
  return failureMessage(resp.status, problem, resp.headers.get("retry-after"));
}

function authenticated(who: string | undefined) {
  store.set({ phase: "authenticated", ...(who ? { who } : {}) });
}

/**
 * Sign in with a local account's password. On success the server has set
 * the session cookie and the store turns authenticated; on failure the
 * store is left as it was and the message for the form is returned.
 */
export async function signIn(username: string, password: string): Promise<string | null> {
  let resp: Response;
  try {
    resp = await apiFetch("POST", "/api/auth/login", { username, password, transport: "cookie" });
  } catch (e) {
    return `Cannot reach the server: ${String(e)}`;
  }
  if (!resp.ok) return failureOf(resp);
  const session = (await resp.json()) as { user?: { username?: string } };
  authenticated(session.user?.username ?? username);
  return null;
}

/**
 * Create the first admin with the one-time setup token the server logged at
 * startup, then sign straight in as it. A 409 means setup closed meanwhile
 * (another browser, or `falcon admin create`): the store moves to the login
 * form and the message says why.
 */
export async function completeSetup(
  setupToken: string,
  username: string,
  password: string,
): Promise<string | null> {
  let resp: Response;
  try {
    resp = await apiFetch("POST", "/api/setup", { setup_token: setupToken, username, password });
  } catch (e) {
    return `Cannot reach the server: ${String(e)}`;
  }
  if (resp.status === 409) return toLoginForm(await failureOf(resp));
  if (!resp.ok) return failureOf(resp);
  const failed = await signIn(username, password);
  return failed === null ? null : toLoginForm(failed);
}

/**
 * Leave setup for the login form. The setup screen unmounts with the
 * phase change, so the reason rides along as `detail` for the form.
 */
function toLoginForm(reason: string): string {
  store.set({ phase: "unauthenticated", detail: reason });
  return reason;
}

/**
 * Probe for an existing sign-in: setup first (no account means nobody can
 * be signed in), then the session cookie via `GET /api/me`. Returns false
 * when neither applies and an interactive login is needed.
 */
async function probeSession(failure?: string): Promise<boolean> {
  const setup = await apiFetch("GET", "/api/setup");
  if (setup.ok && ((await setup.json()) as { required?: boolean }).required === true) {
    store.set({ phase: "setup", ...(failure ? { detail: failure } : {}) });
    return true;
  }
  const me = await apiFetch("GET", "/api/me");
  if (me.ok) {
    authenticated(((await me.json()) as { username?: string }).username);
    return true;
  }
  return false;
}

// --- the identity provider -------------------------------------------------

/** Where the server starts a sign-in that ends at `page` of the app. */
export function issuerLoginUrl(page: string): string {
  return `/api/auth/oidc/login?return_to=${encodeURIComponent(page)}`;
}

/** Leave for the identity provider; it sends the browser back to this page. */
export function loginWithIssuer(): void {
  location.assign(issuerLoginUrl(location.pathname + location.search));
}

/** The sentence for a `sign_in_error` the server sent the browser back with. */
export function signInErrorMessage(code: string): string {
  switch (code) {
    case "issuer_unavailable":
      return "The identity provider cannot be reached. Try again in a while.";
    case "unavailable":
      return "The server cannot sign anyone in right now. Try again in a while.";
    case "expired":
      return "That sign-in took too long, or began in another browser. Try again.";
    case "denied":
      return "The identity provider did not let you in.";
    case "disabled":
      return "Your account is disabled on this server.";
    case "throttled":
      return "Too many sign-ins from your network; try again later.";
    default:
      return "Signing in failed. The server's log says why.";
  }
}

/** Take the `sign_in_error` out of the address, and say what it means. */
export function takeSignInError(): string | undefined {
  const url = new URL(location.href);
  const code = url.searchParams.get("sign_in_error");
  if (code === null) return undefined;
  url.searchParams.delete("sign_in_error");
  history.replaceState(null, "", url.pathname + url.search);
  return signInErrorMessage(code);
}

// --- flow ------------------------------------------------------------------

/**
 * Sign out: `POST /api/auth/logout` deletes the session and clears the
 * cookie. The UI forgets it whatever that answers, since a failed request
 * leaves nothing this browser could still clear. A sign-in at the identity
 * provider stays as it is.
 */
export async function logout(): Promise<void> {
  try {
    await apiFetch("POST", "/api/auth/logout");
  } catch {
    // Unreachable server: the session still expires at its TTL.
  }
  store.set({ phase: "unauthenticated" });
}

/**
 * Boot-time initialisation: dev-noauth skips login entirely. Otherwise
 * first-run setup wins when no account exists, then a session cookie that is
 * still valid, and the login form is the fallback. Setup and the form say
 * `failure` if a sign-in at the identity provider just ended with one.
 */
export async function initAuth(config: FalconUiConfig, failure?: string): Promise<void> {
  cfg = config;
  if (!config.authEnabled) {
    store.set({ phase: "disabled" });
    return;
  }
  store.set({ phase: "pending" });
  try {
    if (await probeSession(failure)) return;
  } catch (e) {
    store.set({ phase: "error", detail: `Cannot reach the server: ${String(e)}` });
    return;
  }
  store.set({ phase: "unauthenticated", ...(failure ? { detail: failure } : {}) });
}

/**
 * The API saw a 401 mid-session. A session is not extended by use, so it has
 * simply expired: back to the login form.
 */
export function onUnauthorized(): void {
  if (!cfg?.authEnabled) return;
  store.set({ phase: "unauthenticated" });
}
