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
    expect(matchRoute("/ui/playback/0193a")).toEqual({ view: "playback", cameraId: "0193a" });
    expect(matchRoute("/ui/faces")).toEqual({ view: "faces" });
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
});
