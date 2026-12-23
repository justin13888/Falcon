// The generated types and openapi-fetch compose (adr/0002): requests go to
// the spec's paths with its query parameters, and responses come back typed.
// svelte-check typechecks this file, so a schema.ts that no longer matches
// these calls fails `npm run check` as well as the tests.
import { describe, expect, it } from "vitest";

import { createFalconClient } from "./client";

function recordingFetch(body: unknown, status = 200) {
  const seen: Request[] = [];
  const fetch = async (request: Request): Promise<Response> => {
    seen.push(request);
    return new Response(JSON.stringify(body), {
      status,
      headers: { "content-type": "application/json" },
    });
  };
  return { fetch, seen };
}

describe("createFalconClient", () => {
  it("decodes GET /version as the spec's BuildIdentity", async () => {
    const { fetch, seen } = recordingFetch({
      version: "0.1.0",
      revision: null,
      license: "AGPL-3.0-only",
      source_url: "https://github.com/justin13888/Falcon",
    });
    const client = createFalconClient({ baseUrl: "http://falcon.test", fetch });

    const { data, error } = await client.GET("/version");

    expect(error).toBeUndefined();
    expect(data?.license).toBe("AGPL-3.0-only");
    expect(seen.map((r) => [r.method, r.url])).toEqual([["GET", "http://falcon.test/version"]]);
  });

  it("sends the spec's paging query for GET /api/cameras", async () => {
    const { fetch, seen } = recordingFetch([]);
    const client = createFalconClient({ baseUrl: "http://falcon.test", fetch });

    const { data } = await client.GET("/api/cameras", {
      params: { query: { limit: 10, offset: 20 } },
    });

    expect(data).toEqual([]);
    expect(seen[0]?.url).toBe("http://falcon.test/api/cameras?limit=10&offset=20");
  });

  it("substitutes path parameters and surfaces a declared error body", async () => {
    const cameraId = "01936d5e-0000-7000-8000-000000000001";
    const problem = { type: "about:blank", title: "Not Found", status: 404 };
    const { fetch, seen } = recordingFetch(problem, 404);
    const client = createFalconClient({ baseUrl: "http://falcon.test", fetch });

    const { data, error, response } = await client.GET("/api/cameras/{camera_id}", {
      params: { path: { camera_id: cameraId } },
    });

    expect(data).toBeUndefined();
    expect(response.status).toBe(404);
    expect(error).toEqual(problem);
    expect(seen[0]?.url).toBe(`http://falcon.test/api/cameras/${cameraId}`);
  });
});
