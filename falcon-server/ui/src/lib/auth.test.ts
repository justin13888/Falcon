// Vitest smoke tests for the pure PKCE helpers (node environment: WebCrypto
// via globalThis.crypto, no DOM needed).
import { describe, expect, it } from "vitest";

import { base64UrlEncode, buildAuthorizeUrl, codeChallenge, decodeJwtPayload, selectBearer } from "./auth";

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
