// Vitest tests for the auth module (node environment, no DOM needed). The
// local-account flows run against a
// stubbed `fetch` that records every request, so each test asserts the wire
// contract (paths, CSRF header, bodies) and the store transition together.
import { get } from "svelte/store";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  CSRF_HEADER,
  apiHeaders,
  auth,
  completeSetup,
  failureMessage,
  initAuth,
  issuerLoginUrl,
  logout,
  onUnauthorized,
  signIn,
  signInErrorMessage,
  takeSignInError,
} from "./auth";
import type { FalconUiConfig } from "./config";

const LOCAL: FalconUiConfig = {
  authEnabled: true,
  localAccounts: true,
  oidc: false,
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
      expect(apiHeaders(m, false)[CSRF_HEADER]).toBe("1");
    }
    for (const m of ["GET", "HEAD", "OPTIONS", "get"]) {
      expect(apiHeaders(m, false)[CSRF_HEADER]).toBeUndefined();
    }
  });

  it("adds the JSON content type to a body", () => {
    expect(apiHeaders("GET", true)).toEqual({ "content-type": "application/json" });
    expect(apiHeaders("GET", false)).toEqual({});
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
    expect(get(auth)).toEqual({ phase: "authenticated", who: "alice" });
  });

  it("falls back to the login form", async () => {
    const calls = stubApi({
      "GET /api/setup": { status: 200, body: { required: false } },
      "GET /api/me": { status: 401, body: problem("unauthenticated") },
    });
    await initAuth(LOCAL);
    expect(get(auth)).toEqual({ phase: "unauthenticated" });
    expect(calls).toHaveLength(2);
  });

  it("says on the login form why the identity provider signed nobody in", async () => {
    const signedOutReplies = {
      "GET /api/setup": { status: 200, body: { required: false } },
      "GET /api/me": { status: 401 },
    };
    stubApi(signedOutReplies);
    await initAuth({ ...LOCAL, oidc: true }, "why");
    expect(get(auth)).toEqual({ phase: "unauthenticated", detail: "why" });
  });

  it("reports an unreachable server", async () => {
    vi.stubGlobal("fetch", () => Promise.reject(new TypeError("network down")));
    await initAuth(LOCAL);
    expect(get(auth).phase).toBe("error");
    expect(get(auth).detail).toContain("network down");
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
    expect(get(auth)).toEqual({ phase: "authenticated", who: "alice" });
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
    expect(get(auth)).toEqual({ phase: "authenticated", who: "root" });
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

describe("the identity provider", () => {
  it("is asked to come back to the page the browser is on", () => {
    expect(issuerLoginUrl("/ui/exports?camera=1&x=2")).toBe(
      "/api/auth/oidc/login?return_to=%2Fui%2Fexports%3Fcamera%3D1%26x%3D2",
    );
  });

  it("has its failure taken out of the address", () => {
    const replaced: string[] = [];
    vi.stubGlobal("location", { href: "https://nvr.example/ui?a=1&sign_in_error=denied" });
    vi.stubGlobal("history", {
      replaceState: (_state: unknown, _title: string, url: string) => replaced.push(url),
    });
    expect(takeSignInError()).toBe(signInErrorMessage("denied"));
    expect(replaced).toEqual(["/ui?a=1"]);
    vi.stubGlobal("location", { href: "https://nvr.example/ui?a=1" });
    expect(takeSignInError()).toBeUndefined();
    expect(replaced).toHaveLength(1);
  });

  it("has a sentence for every failure, and one for those to come", () => {
    const codes = ["issuer_unavailable", "unavailable", "expired", "denied", "disabled"];
    const said = [...codes, "throttled", "failed"].map(signInErrorMessage);
    expect(new Set(said).size).toBe(said.length);
    expect(signInErrorMessage("<b>")).toBe(signInErrorMessage("failed"));
  });
});
