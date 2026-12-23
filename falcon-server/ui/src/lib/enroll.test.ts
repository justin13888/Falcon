// Vitest tests for the enrollment form against a stubbed `fetch`: what is
// posted for the chosen photos, and what the form is told of the answer.
import { afterEach, describe, expect, it, vi } from "vitest";

import { type EnrollForm, emptyForm, submitEnrollment } from "./enroll";

const filled = (files: File[], identityId = ""): EnrollForm => ({
  name: "Carol",
  identityId,
  files: files as unknown as FileList,
});

const photo = (bytes: Uint8Array<ArrayBuffer>, name = "a.jpg") => new File([bytes], name);

/** Answer every request with `status` and `body`, keeping what was sent. */
function stubApi(status: number, body: string) {
  const fetch = vi.fn((_path: string, _init: RequestInit) =>
    Promise.resolve(new Response(body, { status })),
  );
  vi.stubGlobal("fetch", fetch);
  return fetch;
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("submitEnrollment", () => {
  it("posts every photo as bare base64 for a new person", async () => {
    // Every byte value, and longer than one chunk.
    const long = Uint8Array.from({ length: 100_000 }, (_, i) => i % 256);
    const fetch = stubApi(200, "{}");
    const form = filled([photo(long), photo(new Uint8Array([0xff, 0xd8]))]);

    expect(await submitEnrollment(form)).toBeNull();

    expect(fetch).toHaveBeenCalledOnce();
    const [path, init] = fetch.mock.calls[0]!;
    expect([init.method, path]).toEqual(["POST", "/api/faces/enrollments"]);
    const sent = JSON.parse(init.body as string) as { photos: string[] };
    expect(Object.keys(sent).sort()).toEqual(["name", "photos"]);
    expect(sent).toMatchObject({ name: "Carol" });
    expect(sent.photos).toHaveLength(2);
    expect(Uint8Array.from(atob(sent.photos[0]!), (c) => c.charCodeAt(0))).toEqual(long);
    expect(sent.photos[1]).toBe("/9g=");
  });

  it("names the identity the photos join", async () => {
    const fetch = stubApi(200, "{}");
    await submitEnrollment(filled([photo(new Uint8Array([1]))], "id-1"));
    const sent: unknown = JSON.parse(fetch.mock.calls[0]![1].body as string);
    expect(sent).toMatchObject({ identity_id: "id-1" });
  });

  it("returns the server's reason for a refusal", async () => {
    const form = filled([photo(new Uint8Array([1]))]);
    stubApi(422, JSON.stringify({ detail: "photo 1: no face was found" }));
    expect(await submitEnrollment(form)).toBe("photo 1: no face was found");
    stubApi(502, "<html>");
    expect(await submitEnrollment(form)).toBe("Request failed (HTTP 502).");
  });

  it("sends nothing without a photo, or with one it cannot read", async () => {
    const fetch = stubApi(200, "{}");
    expect(await submitEnrollment(filled([]))).toBe("Choose at least one photo.");
    const gone = photo(new Uint8Array([1]), "gone.jpg");
    gone.arrayBuffer = () => Promise.reject(new Error("moved"));
    expect(await submitEnrollment(filled([gone]))).toBe("cannot read gone.jpg");
    expect(fetch).not.toHaveBeenCalled();
  });

  it("reports a server it cannot reach", async () => {
    vi.stubGlobal("fetch", () => Promise.reject(new TypeError("offline")));
    expect(await submitEnrollment(filled([photo(new Uint8Array([1]))]))).toBe("offline");
  });
});

describe("emptyForm", () => {
  it("holds an empty file list, which clears a file input where undefined would not", () => {
    const files = [] as unknown as FileList;
    vi.stubGlobal(
      "DataTransfer",
      class {
        files = files;
      },
    );
    expect(emptyForm()).toEqual({ name: "", identityId: "", files });
    expect(emptyForm().files).toBe(files);
  });
});
