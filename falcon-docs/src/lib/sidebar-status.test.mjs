import { describe, expect, it } from "vitest";
import { badgeSidebar, routeKey } from "./sidebar-status.mjs";
import { navBadge, STATUSES, titleBadge } from "./status-badge.mjs";

describe("status badges", () => {
  it("shows every status on the title and only non-stable ones in navigation", () => {
    for (const status of STATUSES) expect(titleBadge(status)).toBeDefined();
    expect(navBadge("stable")).toBeUndefined();
    expect(navBadge("draft")).toEqual({ text: "Draft", variant: "caution" });
  });

  it("shows nothing for a page with no or an unknown status", () => {
    expect(titleBadge(undefined)).toBeUndefined();
    expect(titleBadge("toString")).toBeUndefined();
    expect(navBadge(undefined)).toBeUndefined();
  });
});

describe("routeKey", () => {
  it("normalizes entry ids and hrefs to the same key", () => {
    expect(routeKey("index")).toBe("");
    expect(routeKey("/")).toBe("");
    expect(routeKey("stream/index")).toBe("stream");
    expect(routeKey("/stream/")).toBe("stream");
    expect(routeKey("/stream/hls/#routes")).toBe("stream/hls");
    expect(routeKey("stream/hls?x=1")).toBe("stream/hls");
  });
});

describe("badgeSidebar", () => {
  const statuses = new Map([
    ["stream/hls", "draft"],
    ["architecture", "stable"],
  ]);
  const link = (href, extra = {}) => ({ type: "link", label: href, href, ...extra });

  it("badges draft pages, inside groups too, and leaves stable ones bare", () => {
    const input = [
      link("/architecture/"),
      { type: "group", label: "Stream", entries: [link("/stream/hls/")] },
    ];
    const out = badgeSidebar(input, statuses);
    expect(out[0].badge).toBeUndefined();
    expect(out[1].badge).toBeUndefined();
    expect(out[1].entries[0].badge).toEqual({ text: "Draft", variant: "caution" });
  });

  it("keeps an existing badge and ignores external and unknown links", () => {
    const own = { text: "New", variant: "note" };
    const out = badgeSidebar(
      [link("/stream/hls/", { badge: own }), link("https://x.test/stream/hls/"), link("/other/")],
      statuses,
    );
    expect(out[0].badge).toBe(own);
    expect(out[1].badge).toBeUndefined();
    expect(out[2].badge).toBeUndefined();
  });

  it("never mutates its input", () => {
    const input = [{ type: "group", label: "Stream", entries: [link("/stream/hls/")] }];
    const snapshot = structuredClone(input);
    badgeSidebar(input, statuses);
    expect(input).toEqual(snapshot);
  });
});
