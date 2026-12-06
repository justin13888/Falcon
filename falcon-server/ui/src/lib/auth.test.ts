// Vitest tests for the auth module (node environment: WebCrypto via
// globalThis.crypto, no DOM needed). The local-account flows run against a
// stubbed `fetch` that records every request, so each test asserts the wire
// contract (paths, CSRF header, bodies) and the store transition together.
import { get } from "svelte/store";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  CSRF_HEADER,
  apiHeaders,
  auth,
  base64UrlEncode,
  buildAuthorizeUrl,
  codeChallenge,
  completeSetup,
  decodeJwtPayload,
  failureMessage,
  initAuth,
  logout,
  oidcConfigured,
  onUnauthorized,
  selectBearer,
  signIn,
  silentRenew,
} from "./auth";
import type { FalconUiConfig } from "./config";

const LOCAL: FalconUiConfig = {
  authEnabled: true,
  issuer: null,
  audience: null,
  clientId: "falcon-web",
  version: null,
  revision: null,
  license: null,
  sourceUrl: null,
};

interface Call {
  method: string;
  path: string;
  headers: Record<string, string>;
  credentials: RequestCredentials | undefined;
  body: unknown;
}

type Reply = { status: number; body?: unknown; headers?: Record<string, string> };

/** Stub `fetch` with one reply per `METHOD path`, recording every call. */
function stubApi(routes: Record<string, Reply | Reply[]>): Call[] {
  const calls: Call[] = [];
  vi.stubGlobal("fetch", (path: string, init: RequestInit = {}) => {
    const method = init.method ?? "GET";
    calls.push({
      method,
      path,
      headers: (init.headers ?? {}) as Record<string, string>,
      credentials: init.credentials,
      body: typeof init.body === "string" ? JSON.parse(init.body) : undefined,
    });
    const entry = routes[`${method} ${path}`];
    const reply = Array.isArray(entry) ? entry.shift() : entry;
    if (!reply) return Promise.reject(new Error(`unexpected ${method} ${path}`));
    return Promise.resolve(
      new Response(reply.body === undefined ? null : JSON.stringify(reply.body), {
        status: reply.status,
        headers: reply.headers ?? {},
      }),
    );
  });
  return calls;
}

const account = (username: string) => ({ user: { username } });
const problem = (detail: string) => ({ type: "about:blank", title: "t", status: 0, detail });

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("apiHeaders", () => {
  it("sends the CSRF header on every unsafe method and only there", () => {
    for (const m of ["POST", "PUT", "PATCH", "DELETE", "post"]) {
      expect(apiHeaders(m, null, false)[CSRF_HEADER]).toBe("1");
    }
    for (const m of ["GET", "HEAD", "OPTIONS", "get"]) {
      expect(apiHeaders(m, null, false)[CSRF_HEADER]).toBeUndefined();
    }
  });

  it("adds the JSON content type and a held bearer token", () => {
    expect(apiHeaders("GET", "tok", true)).toEqual({
      "content-type": "application/json",
      authorization: "Bearer tok",
    });
    expect(apiHeaders("GET", null, false)).toEqual({});
  });
});

describe("failureMessage", () => {
  it("names the Retry-After wait of a throttled sign-in", () => {
    expect(failureMessage(429, null, "30")).toBe("Too many failed attempts; try again in 30 s.");
    expect(failureMessage(429, null, null)).toBe("Too many failed attempts; try again later.");
    expect(failureMessage(429, null, "soon")).toBe("Too many failed attempts; try again later.");
  });

  it("prefers the problem detail, then its title, then the status", () => {
    expect(failureMessage(401, { title: "Invalid credentials", detail: "bad" }, null)).toBe("bad");
    expect(failureMessage(401, { title: "Invalid credentials" }, null)).toBe("Invalid credentials");
    expect(failureMessage(502, null, null)).toBe("Request failed (HTTP 502).");
  });
});

describe("oidcConfigured", () => {
  it("needs auth on, an issuer and a client id", () => {
    expect(oidcConfigured(LOCAL)).toBe(false);
    expect(oidcConfigured({ ...LOCAL, issuer: "https://idp.example" })).toBe(true);
    expect(oidcConfigured({ ...LOCAL, issuer: "https://idp.example", clientId: null })).toBe(false);
    expect(oidcConfigured({ ...LOCAL, issuer: "https://idp.example", authEnabled: false })).toBe(
      false,
    );
  });
});

describe("initAuth", () => {
  it("skips every request under dev-noauth", async () => {
    const calls = stubApi({});
    await initAuth({ ...LOCAL, authEnabled: false });
    expect(get(auth).phase).toBe("disabled");
    expect(calls).toEqual([]);
  });

  it("shows first-run setup while no account exists", async () => {
    const calls = stubApi({ "GET /api/setup": { status: 200, body: { required: true } } });
    await initAuth(LOCAL);
    expect(get(auth)).toEqual({ phase: "setup" });
    expect(calls.map((c) => c.path)).toEqual(["/api/setup"]);
  });

  it("resumes a session cookie that is still valid", async () => {
    stubApi({
      "GET /api/setup": { status: 200, body: { required: false } },
      "GET /api/me": { status: 200, body: { username: "alice" } },
    });
    await initAuth(LOCAL);
    expect(get(auth)).toEqual({ phase: "authenticated", via: "session", who: "alice" });
  });

  it("falls back to the login form without OIDC", async () => {
    const calls = stubApi({
      "GET /api/setup": { status: 200, body: { required: false } },
      "GET /api/me": { status: 401, body: problem("unauthenticated") },
    });
    await initAuth(LOCAL);
    expect(get(auth)).toEqual({ phase: "unauthenticated" });
    expect(calls).toHaveLength(2);
  });

  it("reports an unreachable server", async () => {
    vi.stubGlobal("fetch", () => Promise.reject(new TypeError("network down")));
    await initAuth(LOCAL);
    expect(get(auth).phase).toBe("error");
    expect(get(auth).detail).toContain("network down");
  });
});

describe("a 401 during OIDC silent renewal", () => {
  const OIDC: FalconUiConfig = { ...LOCAL, issuer: "https://idp.test" };

  it("is left to the renewal in flight, which runs once", async () => {
    stubApi({
      "GET /api/setup": { status: 200, body: { required: false } },
      "GET /api/me": { status: 401 },
    });
    const api = globalThis.fetch;
    // Hold issuer discovery open so the boot-time renewal stays in flight.
    const discoveries: ((e: Error) => void)[] = [];
    vi.stubGlobal("fetch", (path: string, init?: RequestInit) =>
      path.startsWith("https://idp.test/")
        ? new Promise((_, reject) => discoveries.push(reject))
        : api(path, init),
    );
    const booting = initAuth(OIDC);
    await vi.waitFor(() => expect(discoveries).toHaveLength(1));
    expect(get(auth)).toEqual({ phase: "pending" });

    // Concurrent 401s and a second renewal request join the one in flight.
    onUnauthorized();
    onUnauthorized();
    expect(get(auth)).toEqual({ phase: "pending" });
    const again = silentRenew();

    for (const fail of discoveries) fail(new Error("issuer down"));
    await booting;
    expect(await again).toBe(false);
    expect(discoveries).toHaveLength(1);
    expect(get(auth).phase).toBe("error");
  });
});

async function signedOut(): Promise<void> {
  stubApi({
    "GET /api/setup": { status: 200, body: { required: false } },
    "GET /api/me": { status: 401 },
  });
  await initAuth(LOCAL);
}

describe("signIn", () => {
  it("posts a cookie login with the CSRF header and turns authenticated", async () => {
    await signedOut();
    const calls = stubApi({ "POST /api/auth/login": { status: 200, body: account("alice") } });
    expect(await signIn("alice", "correct horse")).toBeNull();
    expect(calls).toHaveLength(1);
    const [call] = calls;
    expect(call?.credentials).toBe("same-origin");
    expect(call?.headers[CSRF_HEADER]).toBe("1");
    expect(call?.body).toEqual({
      username: "alice",
      password: "correct horse",
      transport: "cookie",
    });
    expect(get(auth)).toEqual({ phase: "authenticated", via: "session", who: "alice" });
  });

  it("returns the server's uniform message and stays signed out", async () => {
    await signedOut();
    stubApi({
      "POST /api/auth/login": { status: 401, body: problem("invalid username or password") },
    });
    expect(await signIn("alice", "wrong")).toBe("invalid username or password");
    expect(get(auth)).toEqual({ phase: "unauthenticated" });
  });

  it("names the lockout wait", async () => {
    await signedOut();
    stubApi({
      "POST /api/auth/login": { status: 429, body: problem("x"), headers: { "Retry-After": "12" } },
    });
    expect(await signIn("alice", "wrong")).toBe("Too many failed attempts; try again in 12 s.");
    expect(get(auth).phase).toBe("unauthenticated");
  });
});

describe("completeSetup", () => {
  async function inSetup(): Promise<void> {
    stubApi({ "GET /api/setup": { status: 200, body: { required: true } } });
    await initAuth(LOCAL);
  }

  it("creates the first admin and signs straight in as it", async () => {
    await inSetup();
    const calls = stubApi({
      "POST /api/setup": { status: 201, body: { username: "root" } },
      "POST /api/auth/login": { status: 200, body: account("root") },
    });
    expect(await completeSetup(" tok ", "root", "long enough")).toBeNull();
    expect(calls.map((c) => `${c.method} ${c.path}`)).toEqual([
      "POST /api/setup",
      "POST /api/auth/login",
    ]);
    expect(calls[0]?.body).toEqual({
      setup_token: " tok ",
      username: "root",
      password: "long enough",
    });
    expect(get(auth)).toEqual({ phase: "authenticated", via: "session", who: "root" });
  });

  it("keeps the setup screen on a rejected token or password", async () => {
    await inSetup();
    stubApi({
      "POST /api/setup": { status: 400, body: problem("password must be at least 8 characters") },
    });
    expect(await completeSetup("tok", "root", "short")).toBe(
      "password must be at least 8 characters",
    );
    expect(get(auth)).toEqual({ phase: "setup" });
  });

  it("moves to the login form once setup has closed", async () => {
    await inSetup();
    stubApi({
      "POST /api/setup": { status: 409, body: problem("setup is complete: an account exists") },
    });
    expect(await completeSetup("tok", "root", "long enough")).toBe(
      "setup is complete: an account exists",
    );
    // The setup screen unmounts, so the login form must carry the reason.
    expect(get(auth)).toEqual({
      phase: "unauthenticated",
      detail: "setup is complete: an account exists",
    });
  });

  it("carries a failed sign-in after setup into the login form", async () => {
    await inSetup();
    stubApi({
      "POST /api/setup": { status: 201, body: { username: "root" } },
      "POST /api/auth/login": {
        status: 429,
        body: problem("throttled"),
        headers: { "retry-after": "30" },
      },
    });
    const message = "Too many failed attempts; try again in 30 s.";
    expect(await completeSetup("tok", "root", "long enough")).toBe(message);
    expect(get(auth)).toEqual({ phase: "unauthenticated", detail: message });
  });
});

describe("logout and expiry", () => {
  async function signedIn(): Promise<void> {
    await signedOut();
    stubApi({ "POST /api/auth/login": { status: 200, body: account("alice") } });
    await signIn("alice", "correct horse");
  }

  it("ends the server session with the CSRF header", async () => {
    await signedIn();
    const calls = stubApi({ "POST /api/auth/logout": { status: 204 } });
    await logout();
    expect(calls.map((c) => `${c.method} ${c.path}`)).toEqual(["POST /api/auth/logout"]);
    expect(calls[0]?.headers[CSRF_HEADER]).toBe("1");
    expect(get(auth)).toEqual({ phase: "unauthenticated" });
  });

  it("signs out locally even when the server is unreachable", async () => {
    await signedIn();
    vi.stubGlobal("fetch", () => Promise.reject(new TypeError("network down")));
    await logout();
    expect(get(auth)).toEqual({ phase: "unauthenticated" });
  });

  it("returns to the login form when the session expires mid-use", async () => {
    await signedIn();
    const calls = stubApi({});
    onUnauthorized();
    expect(get(auth)).toEqual({ phase: "unauthenticated" });
    expect(calls).toEqual([]);
  });
});

describe("codeChallenge", () => {
  it("matches the RFC 7636 appendix B vector", async () => {
    // verifier → challenge pair straight from the RFC.
    const challenge = await codeChallenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
    expect(challenge).toBe("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
  });
});

describe("base64UrlEncode", () => {
  it("uses the url-safe alphabet with no padding", () => {
    expect(base64UrlEncode(new Uint8Array([251, 255, 190]))).toBe("-_--");
    expect(base64UrlEncode(new Uint8Array([0]))).toBe("AA");
  });
});

describe("buildAuthorizeUrl", () => {
  it("pins S256 and carries state, nonce, and redirect_uri", () => {
    const url = new URL(
      buildAuthorizeUrl("https://idp.example/auth", {
        clientId: "falcon-web",
        redirectUri: "https://nvr.example/ui/auth/callback",
        challenge: "c",
        state: "s",
        nonce: "n",
      }),
    );
    expect(url.searchParams.get("response_type")).toBe("code");
    expect(url.searchParams.get("code_challenge_method")).toBe("S256");
    expect(url.searchParams.get("client_id")).toBe("falcon-web");
    expect(url.searchParams.get("redirect_uri")).toBe("https://nvr.example/ui/auth/callback");
    expect(url.searchParams.get("state")).toBe("s");
    expect(url.searchParams.get("nonce")).toBe("n");
    expect(url.searchParams.get("scope")).toBe("openid profile email");
    expect(url.searchParams.get("prompt")).toBeNull();
  });

  it("adds prompt=none only for silent renewal", () => {
    const url = new URL(
      buildAuthorizeUrl("https://idp.example/auth", {
        clientId: "falcon-web",
        redirectUri: "https://nvr.example/ui/auth/callback",
        challenge: "c",
        state: "s",
        nonce: "n",
        prompt: "none",
      }),
    );
    expect(url.searchParams.get("prompt")).toBe("none");
  });
});

function fakeJwt(payload: Record<string, unknown>): string {
  const b64 = (o: unknown) =>
    btoa(JSON.stringify(o)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  return `${b64({ alg: "RS256" })}.${b64(payload)}.sig`;
}

describe("selectBearer", () => {
  it("prefers a JWT access token", () => {
    const jwt = fakeJwt({ sub: "a" });
    expect(selectBearer({ access_token: jwt, id_token: "x.y.z" })).toBe(jwt);
  });

  it("falls back to the id_token for opaque access tokens", () => {
    expect(selectBearer({ access_token: "opaque", id_token: "x.y.z" })).toBe("x.y.z");
  });

  it("returns null when the response carries nothing usable", () => {
    expect(selectBearer({})).toBeNull();
  });
});

describe("decodeJwtPayload", () => {
  it("round-trips claims", () => {
    expect(decodeJwtPayload(fakeJwt({ sub: "me", exp: 123 }))).toEqual({ sub: "me", exp: 123 });
  });

  it("returns null for garbage", () => {
    expect(decodeJwtPayload("not-a-jwt")).toBeNull();
  });
});
