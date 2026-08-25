// Browser Authorization Code + PKCE against the configured OIDC issuer
// (docs/api/auth.md "Browser login", docs/server/ops-ui.md "Auth: browser
// PKCE"). Falcon stays a pure resource server: this module talks to the
// issuer directly from the browser; the server only ever verifies the bearer
// token that results.
//
// Pinned rules implemented here:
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
  | "unauthenticated" // needs an interactive login
  | "pending" // discovery / silent renewal / code exchange in flight
  | "authenticated"
  | "error";

export interface AuthSnapshot {
  phase: AuthPhase;
  /** Human-readable detail for the error phase. */
  detail?: string;
  /** Subject/email best-effort decoded from the token for the header chip. */
  who?: string;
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

/** The bearer token for GraphQL calls, or null (dev-noauth / logged out). */
export function token(): string | null {
  return accessToken;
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
  store.set({ phase: "authenticated", ...(who ? { who } : {}) });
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

/** Interactive login: full top-level redirect to the issuer. */
export async function login(): Promise<void> {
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
 */
export async function silentRenew(): Promise<boolean> {
  if (!cfg?.authEnabled || !cfg.clientId) return false;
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

/** Clear the in-memory token and end the issuer session (auth.md). */
export async function logout(): Promise<void> {
  accessToken = null;
  if (renewTimer !== null) clearTimeout(renewTimer);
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
 * Boot-time initialisation: dev-noauth skips login entirely (ops-ui.md);
 * otherwise a reload has no in-memory token, so try one silent renewal and
 * fall back to the interactive login button.
 */
export async function initAuth(config: FalconUiConfig): Promise<void> {
  cfg = config;
  if (!config.authEnabled) {
    store.set({ phase: "disabled" });
    return;
  }
  store.set({ phase: "pending" });
  await silentRenew();
}

/** GraphQL saw a 401: the token aged out mid-session — renew, then re-login. */
export function onUnauthorized(): void {
  if (!cfg?.authEnabled) return;
  accessToken = null;
  void silentRenew();
}
