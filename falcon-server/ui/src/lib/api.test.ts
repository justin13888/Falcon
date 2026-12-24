import { afterEach, describe, expect, it, vi } from "vitest";

import { ApiError, all, api, describeError, ok } from "./api";
import { CSRF_HEADER } from "./auth";

/** Answer every request with `response`, keeping the requests. */
function answering(response: () => Response): Request[] {
  const requests: Request[] = [];
  vi.stubGlobal("fetch", (request: Request) => {
    requests.push(request);
    return Promise.resolve(response());
  });
  return requests;
}

const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", ...headers },
  });

afterEach(() => vi.unstubAllGlobals());

describe("api", () => {
  it("sends the CSRF header with every write and with no read", async () => {
    const requests = answering(() => json(200, []));
    await api.GET("/api/cameras", { params: { query: { limit: 1 } } });
    await api.POST("/api/alerts/test");
    expect(requests[0]?.headers.has(CSRF_HEADER)).toBe(false);
    expect(requests[0]?.url).toBe("http://localhost/api/cameras?limit=1");
    expect(requests[1]?.headers.get(CSRF_HEADER)).toBe("1");
  });

  it("sends a list parameter once for each value", async () => {
    const requests = answering(() => json(200, { items: [] }));
    await api.GET("/api/review/search", { params: { query: { label: ["person", "car"] } } });
    expect(new URL(requests[0]?.url ?? "").searchParams.getAll("label")).toEqual(["person", "car"]);
  });
});

describe("ok", () => {
  it("returns what the server answered", async () => {
    answering(() => json(200, { required: false }));
    expect(await ok(api.GET("/api/setup"))).toEqual({ required: false });
  });

  it("throws the problem's own sentence", async () => {
    answering(() => json(409, { title: "Conflict", detail: "the name is taken" }));
    const refused = await ok(api.GET("/api/cameras")).catch((e: unknown) => e);
    expect(refused).toBeInstanceOf(ApiError);
    expect(refused).toMatchObject({ status: 409, message: "the name is taken" });
  });

  it("survives an answer that is not a problem", async () => {
    answering(() => new Response("<h1>Bad gateway</h1>", { status: 502 }));
    await expect(ok(api.GET("/api/cameras"))).rejects.toThrow("Request failed (HTTP 502).");
  });
});

describe("describeError", () => {
  it("says when there was no answer", () => {
    expect(describeError(new TypeError("Failed to fetch"))).toBe("The server cannot be reached.");
    expect(describeError(new Error("why"))).toBe("why");
  });
});

describe("all", () => {
  it("asks until a page is not full", async () => {
    const rows = Array.from({ length: 1100 }, (_, i) => i);
    const asked: number[] = [];
    const got = await all(async (limit, offset) => {
      asked.push(offset);
      return rows.slice(offset, offset + limit);
    });
    expect(got).toEqual(rows);
    expect(asked).toEqual([0, 500, 1000]);
  });
});
