// Browser sign-in, two ways (adr/0005, adr/0039):
//
// 1. Local accounts, the default: a username/password form posts to
//    `POST /api/auth/login`, which sets the HttpOnly SameSite=Strict
//    `falcon_session` cookie. The browser then sends the cookie itself, so
//    no secret is ever readable from JavaScript; every non-GET request adds
//    the `X-Falcon-CSRF` header the server demands of cookie callers. A
//    server with no account yet answers `GET /api/setup` with
//    `required: true`, and the UI shows the first-run setup screen instead.
// 2. OIDC, only when `auth.issuer` and `auth.browser_client_id` are
//    configured: Authorization Code + PKCE against the issuer, straight from
//    the browser; the server only ever verifies the bearer token that
//    results.
//
// Pinned rules for the OIDC path:
// - S256 challenge only; `state` and `nonce` on every authorization request.
// - `code_verifier`/`state` sit in sessionStorage for the redirect
//   round-trip ONLY and are removed on completion.
// - The access token lives in JavaScript memory only — never localStorage,
//   never sessionStorage, never a cookie (auth.md D6).
// - The redirect target `/ui/auth/callback` is a static SPA route; no Rust
//   handler parses the authorization code (auth.md D5).
// - Silent renewal via `prompt=none` in a hidden iframe, at exp − 60 s and on
//   a reload with no in-memory token.

import { writable, type Readable } from "svelte/store";
import type { FalconUiConfig } from "./config";

export type AuthPhase =
  | "disabled" // dev-noauth: requests go out unauthenticated
  | "setup" // no account exists yet: first-run setup creates the first admin
  | "unauthenticated" // needs an interactive login
  | "pending" // session probe / discovery / silent renewal / code exchange in flight
  | "authenticated"
  | "error";

/** How an authenticated browser proves itself to the server. */
export type AuthVia = "session" | "oidc";

export interface AuthSnapshot {
  phase: AuthPhase;
  /**
   * Human-readable detail for the error phase, or the reason first-run
   * setup ended on the login form instead of signed in.
   */
  detail?: string;
  /** Username, or subject/email decoded from the OIDC token, for the header chip. */
  who?: string;
  /** Set in the authenticated phase: what `logout` has to end. */
  via?: AuthVia;
}

interface Discovery {
  authorization_endpoint: string;
  token_endpoint: string;
  end_session_endpoint?: string;
}

interface TokenResponse {
  access_token?: string;
  id_token?: string;
  expires_in?: number;
  token_type?: string;
}

const VERIFIER_KEY = "falcon.pkce.verifier";
const STATE_KEY = "falcon.pkce.state";
const NONCE_KEY = "falcon.pkce.nonce";
/** Renew this long before `exp` (auth.md: exp − 60 s). */
const RENEW_MARGIN_MS = 60_000;
/** Give a silent-renew iframe this long before declaring the session gone. */
const SILENT_RENEW_TIMEOUT_MS = 10_000;

const store = writable<AuthSnapshot>({ phase: "pending" });
/** Reactive auth state for the UI. */
export const auth: Readable<AuthSnapshot> = { subscribe: store.subscribe };

// Memory-only token state (auth.md D6).
let accessToken: string | null = null;
let cfg: FalconUiConfig | null = null;
let discovery: Discovery | null = null;
let renewTimer: ReturnType<typeof setTimeout> | null = null;

/** How the current authenticated state was reached, or null. */
let via: AuthVia | null = null;

/** The OIDC silent renewal in flight, which every caller and 401 joins. */
let renewing: Promise<boolean> | null = null;

/** The OIDC bearer token for API calls, or null (session cookie / dev-noauth / logged out). */
export function token(): string | null {
  return accessToken;
}

/** Whether this deployment offers the OIDC sign-in path at all. */
export function oidcConfigured(config: FalconUiConfig): boolean {
  return config.authEnabled && config.issuer !== null && config.clientId !== null;
}

// --- local accounts: cookie session ---------------------------------------

/** The header an unsafe cookie-authenticated request must carry (adr/0039). */
export const CSRF_HEADER = "X-Falcon-CSRF";

/**
 * Headers for a same-origin API request. Any method but GET, HEAD and
 * OPTIONS carries `X-Falcon-CSRF`, which a cross-site form cannot send and
 * the server requires alongside the session cookie; its value is not
 * checked. An OIDC bearer token rides along when one is held.
 */
export function apiHeaders(
  method: string,
  bearer: string | null,
  json: boolean,
): Record<string, string> {
  const headers: Record<string, string> = {};
  if (json) headers["content-type"] = "application/json";
  if (!["GET", "HEAD", "OPTIONS"].includes(method.toUpperCase())) headers[CSRF_HEADER] = "1";
  if (bearer) headers["authorization"] = `Bearer ${bearer}`;
  return headers;
}

/** A same-origin request to the REST API, cookie and CSRF header included. */
export function apiFetch(method: string, path: string, body?: unknown): Promise<Response> {
  return fetch(path, {
    method,
    credentials: "same-origin",
    headers: apiHeaders(method, accessToken, body !== undefined),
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

function authenticated(who: string | undefined, how: AuthVia) {
  via = how;
  store.set({ phase: "authenticated", via: how, ...(who ? { who } : {}) });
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
  authenticated(session.user?.username ?? username, "session");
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
async function probeSession(): Promise<boolean> {
  const setup = await apiFetch("GET", "/api/setup");
  if (setup.ok && ((await setup.json()) as { required?: boolean }).required === true) {
    via = null;
    store.set({ phase: "setup" });
    return true;
  }
  const me = await apiFetch("GET", "/api/me");
  if (me.ok) {
    authenticated(((await me.json()) as { username?: string }).username, "session");
    return true;
  }
  return false;
}

// --- small pure helpers (unit-tested in auth.test.ts) ----------------------

export function base64UrlEncode(bytes: Uint8Array): string {
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/** 32 random bytes, base64url — the RFC 7636 `code_verifier`. */
export function randomVerifier(): string {
  const bytes = new Uint8Array(32);
  crypto.getRandomValues(bytes);
  return base64UrlEncode(bytes);
}

/** `code_challenge = BASE64URL(SHA256(verifier))`, method S256 only. */
export async function codeChallenge(verifier: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier));
  return base64UrlEncode(new Uint8Array(digest));
}

export interface AuthorizeParams {
  clientId: string;
  redirectUri: string;
  challenge: string;
  state: string;
  nonce: string;
  prompt?: "none";
}

export function buildAuthorizeUrl(endpoint: string, p: AuthorizeParams): string {
  const url = new URL(endpoint);
  url.searchParams.set("response_type", "code");
  url.searchParams.set("client_id", p.clientId);
  url.searchParams.set("redirect_uri", p.redirectUri);
  url.searchParams.set("scope", "openid profile email");
  url.searchParams.set("code_challenge", p.challenge);
  url.searchParams.set("code_challenge_method", "S256");
  url.searchParams.set("state", p.state);
  url.searchParams.set("nonce", p.nonce);
  if (p.prompt) url.searchParams.set("prompt", p.prompt);
  return url.toString();
}

/** Decode a JWT payload without verifying — display + expiry hints only. */
export function decodeJwtPayload(jwt: string): Record<string, unknown> | null {
  const parts = jwt.split(".");
  if (parts.length !== 3 || parts[1] === undefined) return null;
  try {
    const b64 = parts[1].replace(/-/g, "+").replace(/_/g, "/");
    return JSON.parse(atob(b64)) as Record<string, unknown>;
  } catch {
    return null;
  }
}

/**
 * Prefer the access token when the issuer mints JWT access tokens (dex
 * does); fall back to the id_token, which always is one. Falcon verifies
 * whichever JWT arrives against issuer + audience.
 */
export function selectBearer(resp: TokenResponse): string | null {
  if (resp.access_token && resp.access_token.split(".").length === 3) return resp.access_token;
  return resp.id_token ?? null;
}

// --- flow ------------------------------------------------------------------

function redirectUri(): string {
  return `${location.origin}/ui/auth/callback`;
}

async function ensureDiscovery(): Promise<Discovery> {
  if (discovery) return discovery;
  if (!cfg?.issuer) throw new Error("auth.issuer not configured");
  const base = cfg.issuer.replace(/\/$/, "");
  const resp = await fetch(`${base}/.well-known/openid-configuration`);
  if (!resp.ok) throw new Error(`issuer discovery failed: ${resp.status}`);
  discovery = (await resp.json()) as Discovery;
  return discovery;
}

function scheduleRenew(bearer: string, expiresInSecs?: number) {
  if (renewTimer !== null) clearTimeout(renewTimer);
  let expMs: number | null = null;
  const claims = decodeJwtPayload(bearer);
  if (claims && typeof claims["exp"] === "number") expMs = claims["exp"] * 1000;
  else if (expiresInSecs) expMs = Date.now() + expiresInSecs * 1000;
  if (expMs === null) return;
  const delay = Math.max(0, expMs - Date.now() - RENEW_MARGIN_MS);
  renewTimer = setTimeout(() => void silentRenew(), delay);
}

function adopt(resp: TokenResponse, nonce: string | null) {
  const bearer = selectBearer(resp);
  if (!bearer) throw new Error("token response carried no usable token");
  // Best-effort nonce check on the id_token (the token endpoint was reached
  // over TLS with PKCE, so this guards against injected responses).
  if (nonce && resp.id_token) {
    const claims = decodeJwtPayload(resp.id_token);
    if (claims && claims["nonce"] !== nonce) throw new Error("id_token nonce mismatch");
  }
  accessToken = bearer;
  const claims = decodeJwtPayload(bearer);
  const who =
    (typeof claims?.["email"] === "string" && claims["email"]) ||
    (typeof claims?.["sub"] === "string" && claims["sub"]) ||
    undefined;
  authenticated(who, "oidc");
  scheduleRenew(bearer, resp.expires_in);
}

async function exchangeCode(code: string, verifier: string): Promise<TokenResponse> {
  if (!cfg?.clientId) throw new Error("auth.browser_client_id not configured");
  const d = await ensureDiscovery();
  const body = new URLSearchParams({
    grant_type: "authorization_code",
    code,
    redirect_uri: redirectUri(),
    client_id: cfg.clientId,
    code_verifier: verifier,
  });
  const resp = await fetch(d.token_endpoint, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body,
  });
  if (!resp.ok) throw new Error(`token exchange failed: ${resp.status}`);
  return (await resp.json()) as TokenResponse;
}

/** Interactive OIDC login: full top-level redirect to the issuer. */
export async function loginWithIssuer(): Promise<void> {
  if (!cfg?.clientId) {
    store.set({ phase: "error", detail: "auth.browser_client_id not configured" });
    return;
  }
  try {
    const d = await ensureDiscovery();
    const verifier = randomVerifier();
    const state = randomVerifier();
    const nonce = randomVerifier();
    // Redirect round-trip only; removed in completeLogin (auth.md flow §2).
    sessionStorage.setItem(VERIFIER_KEY, verifier);
    sessionStorage.setItem(STATE_KEY, state);
    sessionStorage.setItem(NONCE_KEY, nonce);
    location.assign(
      buildAuthorizeUrl(d.authorization_endpoint, {
        clientId: cfg.clientId,
        redirectUri: redirectUri(),
        challenge: await codeChallenge(verifier),
        state,
        nonce,
      }),
    );
  } catch (e) {
    store.set({ phase: "error", detail: String(e) });
  }
}

/**
 * Handle the `/ui/auth/callback` landing.
 *
 * Inside a silent-renew iframe the page only relays `code`/`state` to the
 * parent window and renders nothing. In the top-level window it validates
 * `state` BEFORE exchanging (auth.md flow §6), exchanges the code with the
 * verifier, and hands the history entry back to `/ui`.
 *
 * Returns true when the app should NOT mount (iframe relay case).
 */
export async function completeLogin(config: FalconUiConfig): Promise<boolean> {
  cfg = config;
  const params = new URLSearchParams(location.search);
  const code = params.get("code");
  const state = params.get("state");
  if (window.parent !== window) {
    // Silent-renew relay: the parent holds verifier/state in memory.
    window.parent.postMessage({ type: "falcon:auth-code", code, state }, location.origin);
    return true;
  }
  const storedState = sessionStorage.getItem(STATE_KEY);
  const verifier = sessionStorage.getItem(VERIFIER_KEY);
  const nonce = sessionStorage.getItem(NONCE_KEY);
  sessionStorage.removeItem(STATE_KEY);
  sessionStorage.removeItem(VERIFIER_KEY);
  sessionStorage.removeItem(NONCE_KEY);
  history.replaceState(null, "", "/ui");
  const error = params.get("error");
  if (error) {
    store.set({ phase: "error", detail: `issuer returned ${error}` });
    return false;
  }
  if (!code || !state || !verifier || state !== storedState) {
    // A mismatched state aborts without exchanging (auth.md flow §6).
    store.set({ phase: "error", detail: "state mismatch or missing code" });
    return false;
  }
  try {
    adopt(await exchangeCode(code, verifier), nonce);
  } catch (e) {
    store.set({ phase: "error", detail: String(e) });
  }
  return false;
}

/**
 * Silent renewal (auth.md "Refresh", default shape): run the authorization
 * request in a hidden iframe with `prompt=none`. The callback page inside the
 * iframe posts `code`/`state` back; verifier and state never leave memory
 * here. Resolves true on success, false when an interactive login is needed.
 * A call while a renewal runs joins it rather than starting a second one.
 */
export function silentRenew(): Promise<boolean> {
  if (renewing === null) {
    renewing = renewOnce().finally(() => {
      renewing = null;
    });
  }
  return renewing;
}

async function renewOnce(): Promise<boolean> {
  if (!cfg || !oidcConfigured(cfg) || !cfg.clientId) return false;
  store.update((s) => (s.phase === "authenticated" ? s : { phase: "pending" }));
  try {
    const d = await ensureDiscovery();
    const verifier = randomVerifier();
    const state = randomVerifier();
    const nonce = randomVerifier();
    const url = buildAuthorizeUrl(d.authorization_endpoint, {
      clientId: cfg.clientId,
      redirectUri: redirectUri(),
      challenge: await codeChallenge(verifier),
      state,
      nonce,
      prompt: "none",
    });
    const code = await new Promise<string | null>((resolve) => {
      const iframe = document.createElement("iframe");
      iframe.hidden = true;
      const cleanup = (result: string | null) => {
        window.removeEventListener("message", onMessage);
        clearTimeout(timer);
        iframe.remove();
        resolve(result);
      };
      const timer = setTimeout(() => cleanup(null), SILENT_RENEW_TIMEOUT_MS);
      const onMessage = (evt: MessageEvent) => {
        if (evt.origin !== location.origin) return;
        const data = evt.data as { type?: string; code?: string | null; state?: string | null };
        if (data?.type !== "falcon:auth-code") return;
        cleanup(data.state === state && data.code ? data.code : null);
      };
      window.addEventListener("message", onMessage);
      iframe.src = url;
      document.body.appendChild(iframe);
    });
    if (!code) {
      accessToken = null;
      store.set({ phase: "unauthenticated" });
      return false;
    }
    adopt(await exchangeCode(code, verifier), nonce);
    return true;
  } catch (e) {
    accessToken = null;
    store.set({ phase: "error", detail: String(e) });
    return false;
  }
}

/**
 * Sign out. A cookie session is ended on the server (`POST
 * /api/auth/logout` deletes it and clears the cookie); the UI forgets it
 * whatever that answers, since a failed request leaves nothing this browser
 * could still clear. An OIDC sign-in drops the in-memory token and ends the
 * issuer session (auth.md).
 */
export async function logout(): Promise<void> {
  const was = via;
  via = null;
  accessToken = null;
  if (renewTimer !== null) clearTimeout(renewTimer);
  if (was === "session") {
    try {
      await apiFetch("POST", "/api/auth/logout");
    } catch {
      // Unreachable server: the session still expires at its TTL.
    }
    store.set({ phase: "unauthenticated" });
    return;
  }
  store.set({ phase: "unauthenticated" });
  try {
    const d = await ensureDiscovery();
    if (d.end_session_endpoint) {
      location.assign(d.end_session_endpoint);
      return;
    }
  } catch {
    // No end_session_endpoint reachable — local logout only.
  }
}

/**
 * Boot-time initialisation: dev-noauth skips login entirely (ops-ui.md).
 * Otherwise first-run setup wins when no account exists, then a session
 * cookie that is still valid; failing both, an OIDC deployment tries one
 * silent renewal (a reload has no in-memory token), and the login form is
 * the fallback.
 */
export async function initAuth(config: FalconUiConfig): Promise<void> {
  cfg = config;
  via = null;
  if (!config.authEnabled) {
    store.set({ phase: "disabled" });
    return;
  }
  store.set({ phase: "pending" });
  try {
    if (await probeSession()) return;
  } catch (e) {
    store.set({ phase: "error", detail: `Cannot reach the server: ${String(e)}` });
    return;
  }
  if (oidcConfigured(config)) {
    await silentRenew();
    return;
  }
  store.set({ phase: "unauthenticated" });
}

/**
 * The API saw a 401 mid-session. A cookie session is not extended by use,
 * so it has simply expired: back to the login form. An OIDC token is
 * renewed silently first. While a renewal runs, a 401 (another request
 * that carried the expired token) is left to it: the renewal alone
 * decides between a fresh token and the login form.
 */
export function onUnauthorized(): void {
  if (!cfg?.authEnabled) return;
  if (renewing !== null) return;
  accessToken = null;
  if (via === "oidc") {
    via = null;
    void silentRenew();
    return;
  }
  via = null;
  store.set({ phase: "unauthenticated" });
}
