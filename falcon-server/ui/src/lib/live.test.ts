// Token handling for the players (docs/api/auth.md "Stream tokens").
import { describe, expect, it } from "vitest";

import { renewalDelay, withToken } from "./live";

describe("withToken", () => {
  it("replaces the token a playlist wrote and keeps the other parameters", () => {
    expect(withToken("/streams/c/segments/1.m4s?rec=r&token=old", "1.new-_")).toBe(
      "/streams/c/segments/1.m4s?rec=r&token=1.new-_",
    );
    expect(withToken("https://nvr.example/a.m3u8?_HLS_msn=7&token=old", "2.t")).toBe(
      "https://nvr.example/a.m3u8?_HLS_msn=7&token=2.t",
    );
  });

  it("adds one where there is none", () => {
    expect(withToken("/a.m3u8", "1.t")).toBe("/a.m3u8?token=1.t");
  });
});

describe("renewalDelay", () => {
  it("is half the time left, and does not spin when the clock runs ahead", () => {
    const now = Date.parse("2026-12-01T00:00:00Z");
    expect(renewalDelay("2026-12-01T00:10:00Z", now)).toBe(300_000);
    expect(renewalDelay("2026-11-30T00:00:00Z", now)).toBe(30_000);
  });
});
