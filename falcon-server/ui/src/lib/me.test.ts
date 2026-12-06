// Vitest tests for the current-user store against a stubbed `fetch`: admin
// gating follows the credential's permissions, and a 401 both forgets the
// user and hands the expiry to the auth store.
import { get } from "svelte/store";
import { afterEach, describe, expect, it, vi } from "vitest";

import { auth, initAuth, signIn } from "./auth";
import type { FalconUiConfig } from "./config";
import { type Me, isAdmin, me, refreshMe } from "./me";

const LOCAL: FalconUiConfig = {
  authEnabled: true,
  issuer: null,
  audience: null,
  clientId: null,
  version: null,
  revision: null,
  license: null,
  sourceUrl: null,
};

const user = (role: Me["role"], permissions: Me["permissions"]): Me => ({
  id: "u1",
  username: "alice",
  role,
  permissions,
  all_cameras: true,
  cameras: [],
  credential: "session",
});

/** Stub `fetch` with one reply per `METHOD path`; anything else rejects. */
function stubApi(routes: Record<string, { status: number; body?: unknown }>): void {
  vi.stubGlobal("fetch", (path: string, init: RequestInit = {}) => {
    const reply = routes[`${init.method ?? "GET"} ${path}`];
    if (!reply) return Promise.reject(new Error(`unexpected ${path}`));
    const body = reply.body === undefined ? null : JSON.stringify(reply.body);
    return Promise.resolve(new Response(body, { status: reply.status }));
  });
}

async function signedIn(): Promise<void> {
  stubApi({
    "GET /api/setup": { status: 200, body: { required: false } },
    "GET /api/me": { status: 401 },
    "POST /api/auth/login": { status: 200, body: { user: { username: "alice" } } },
  });
  await initAuth(LOCAL);
  await signIn("alice", "correct horse");
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("isAdmin", () => {
  it("follows the credential's admin permission, not the role", async () => {
    await signedIn();
    stubApi({ "GET /api/me": { status: 200, body: user("admin", ["view", "operate"]) } });
    await refreshMe();
    expect(get(me)?.role).toBe("admin");
    expect(get(isAdmin)).toBe(false);

    stubApi({ "GET /api/me": { status: 200, body: user("admin", ["view", "operate", "admin"]) } });
    await refreshMe();
    expect(get(isAdmin)).toBe(true);
  });

  it("is false with no user", async () => {
    stubApi({ "GET /api/me": { status: 500 } });
    await refreshMe();
    expect(get(me)).toBeNull();
    expect(get(isAdmin)).toBe(false);
  });
});

describe("refreshMe", () => {
  it("forgets the user and returns to the login form on a 401", async () => {
    await signedIn();
    stubApi({ "GET /api/me": { status: 200, body: user("admin", ["view", "operate", "admin"]) } });
    await refreshMe();
    expect(get(isAdmin)).toBe(true);

    stubApi({ "GET /api/me": { status: 401 } });
    await refreshMe();
    expect(get(me)).toBeNull();
    expect(get(isAdmin)).toBe(false);
    expect(get(auth)).toEqual({ phase: "unauthenticated" });
  });

  it("forgets the user when the server is unreachable", async () => {
    await signedIn();
    stubApi({ "GET /api/me": { status: 200, body: user("viewer", ["view"]) } });
    await refreshMe();
    expect(get(me)?.username).toBe("alice");

    vi.stubGlobal("fetch", () => Promise.reject(new TypeError("network down")));
    await refreshMe();
    expect(get(me)).toBeNull();
  });
});
