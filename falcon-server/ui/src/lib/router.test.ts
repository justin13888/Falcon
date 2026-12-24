// Route-table tests: every documented client route (ops-ui.md "Serving")
// resolves, and unknown paths fall back to the dashboard rather than a blank
// page.
import { describe, expect, it } from "vitest";

import { matchRoute } from "./router";

describe("matchRoute", () => {
  it("maps the documented client routes", () => {
    expect(matchRoute("/ui")).toEqual({ view: "dashboard" });
    expect(matchRoute("/ui/")).toEqual({ view: "dashboard" });
    expect(matchRoute("/ui/cameras")).toEqual({ view: "cameras" });
    expect(matchRoute("/ui/cameras/0193a")).toEqual({ view: "camera", cameraId: "0193a" });
    expect(matchRoute("/ui/playback/0193a")).toEqual({
      view: "playback",
      cameraId: "0193a",
      atMs: null,
    });
    expect(matchRoute("/ui/faces")).toEqual({ view: "faces" });
  });

  it("maps a camera's own pages, and the page that adds one", () => {
    expect(matchRoute("/ui/cameras/new")).toEqual({ view: "camera-new" });
    const of = { cameraId: "0193a" };
    expect(matchRoute("/ui/cameras/0193a/zones")).toEqual({ view: "camera-zones", ...of });
    expect(matchRoute("/ui/cameras/0193a/settings")).toEqual({ view: "camera-settings", ...of });
    expect(matchRoute("/ui/cameras/0193a/zones/1")).toEqual({ view: "dashboard" });
  });

  it("maps the single pages", () => {
    for (const view of ["review", "search", "exports", "alerts", "users", "system", "account"]) {
      expect(matchRoute(`/ui/${view}`)).toEqual({ view });
      expect(matchRoute(`/ui/${view}/x`)).toEqual({ view: "dashboard" });
    }
  });

  it("tolerates trailing slashes", () => {
    expect(matchRoute("/ui/cameras/")).toEqual({ view: "cameras" });
    expect(matchRoute("/ui/faces/")).toEqual({ view: "faces" });
  });

  it("falls back to the dashboard for unknown paths", () => {
    expect(matchRoute("/ui/nonsense")).toEqual({ view: "dashboard" });
    expect(matchRoute("/ui/playback")).toEqual({ view: "dashboard" });
    expect(matchRoute("/ui/cameras/a/b")).toEqual({ view: "dashboard" });
  });

  // Event feeds deep-link to a moment: /ui/playback/{id}?at=<ISO instant>.
  it("parses the ?at= instant on the playback route", () => {
    const at = "2026-08-31T12:34:56.000Z";
    expect(matchRoute(`/ui/playback/0193a?at=${encodeURIComponent(at)}`)).toEqual({
      view: "playback",
      cameraId: "0193a",
      atMs: Date.parse(at),
    });
  });

  // An unparseable instant must not refuse to open the timeline -- falling
  // back to the default window is strictly better than a blank page.
  it("falls back to no instant when ?at= is unparseable", () => {
    expect(matchRoute("/ui/playback/0193a?at=not-a-date")).toEqual({
      view: "playback",
      cameraId: "0193a",
      atMs: null,
    });
  });

  it("ignores a query string on routes that take no instant", () => {
    expect(matchRoute("/ui/faces?at=2026-01-01T00:00:00Z")).toEqual({ view: "faces" });
  });
});
