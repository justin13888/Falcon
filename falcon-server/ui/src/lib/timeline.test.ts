// Timeline math tests (ops-ui.md "Playback timeline"): page merging, the
// server-mirrored gap rule (api/graphql.md, tolerance 1.0 s), wall-clock ↔
// VOD-media-offset mapping, and the VOD range/URL helpers (stream/hls.md).
import { describe, expect, it } from "vitest";

import {
  computeGaps,
  instantAtFraction,
  instantForMediaOffset,
  isValidVodRange,
  mediaOffsetForInstant,
  mergePages,
  recordingBoundaries,
  vodUrlForRange,
  windowFraction,
  VOD_MAX_SPAN_MS,
  type TimelineSegment,
} from "./timeline";

const T0 = Date.parse("2026-08-21T10:00:00.000Z");
const sec = (s: number) => T0 + s * 1000;

/** Two recordings: [0s,4s) + [4s,8s) in A, a 10 s hole, then [18s,22s) in B. */
const SEGMENTS: TimelineSegment[] = [
  { recordingId: "A", startMs: sec(0), durationMs: 4000 },
  { recordingId: "A", startMs: sec(4), durationMs: 4000 },
  { recordingId: "B", startMs: sec(18), durationMs: 4000 },
];

describe("mergePages", () => {
  it("flattens recordings chronologically across pages", () => {
    const merged = mergePages([
      {
        hasMore: true,
        recordings: [
          {
            recordingId: "A",
            segments: [
              { startedAt: new Date(sec(0)).toISOString(), durationSeconds: 4 },
              { startedAt: new Date(sec(4)).toISOString(), durationSeconds: 4 },
            ],
          },
        ],
      },
      {
        hasMore: false,
        recordings: [
          {
            recordingId: "B",
            segments: [{ startedAt: new Date(sec(18)).toISOString(), durationSeconds: 4 }],
          },
        ],
      },
    ]);
    expect(merged).toEqual(SEGMENTS);
  });
});

describe("computeGaps", () => {
  it("emits one gap for a hole beyond the 1 s tolerance", () => {
    const gaps = computeGaps(SEGMENTS, sec(0), sec(22));
    expect(gaps).toEqual([{ startMs: sec(8), endMs: sec(18) }]);
  });

  it("absorbs sub-tolerance muxer rounding", () => {
    const segs: TimelineSegment[] = [
      { recordingId: "A", startMs: sec(0), durationMs: 3999 },
      { recordingId: "A", startMs: sec(4), durationMs: 4000 },
    ];
    expect(computeGaps(segs, sec(0), sec(8))).toEqual([]);
  });

  it("emits leading and trailing gaps against the window", () => {
    const gaps = computeGaps(SEGMENTS, sec(-10), sec(30));
    expect(gaps).toEqual([
      { startMs: sec(-10), endMs: sec(0) },
      { startMs: sec(8), endMs: sec(18) },
      { startMs: sec(22), endMs: sec(30) },
    ]);
  });

  it("treats an empty window as one whole-window gap, not an error", () => {
    expect(computeGaps([], sec(0), sec(60))).toEqual([{ startMs: sec(0), endMs: sec(60) }]);
  });
});

describe("mediaOffsetForInstant", () => {
  it("maps an instant inside a segment onto the contiguous media timeline", () => {
    expect(mediaOffsetForInstant(SEGMENTS, sec(5))).toEqual({ offsetSeconds: 5, inGap: false });
  });

  it("skips the hole: media time is the running sum of durations only", () => {
    // 19 s wall clock = 1 s into recording B = 8 s of prior footage + 1 s.
    expect(mediaOffsetForInstant(SEGMENTS, sec(19))).toEqual({ offsetSeconds: 9, inGap: false });
  });

  it("flags a gap and seeks to the next footage", () => {
    expect(mediaOffsetForInstant(SEGMENTS, sec(12))).toEqual({ offsetSeconds: 8, inGap: true });
  });

  it("clamps past-the-end instants to the end of footage", () => {
    expect(mediaOffsetForInstant(SEGMENTS, sec(60))).toEqual({ offsetSeconds: 12, inGap: true });
  });
});

describe("instantForMediaOffset", () => {
  it("round-trips through mediaOffsetForInstant across the hole", () => {
    expect(instantForMediaOffset(SEGMENTS, 9)).toBe(sec(19));
    expect(instantForMediaOffset(SEGMENTS, 5)).toBe(sec(5));
  });

  it("clamps beyond-footage offsets to the last segment end", () => {
    expect(instantForMediaOffset(SEGMENTS, 999)).toBe(sec(22));
  });

  it("returns null with no footage", () => {
    expect(instantForMediaOffset([], 3)).toBeNull();
  });
});

describe("vodUrlForRange", () => {
  it("rewrites start/end as Z-suffixed RFC 3339 with millisecond precision", () => {
    const url = vodUrlForRange(
      "http://nvr.example/streams/cam1/vod.m3u8?start=2026-08-21T00:00:00.000Z&end=2026-08-21T01:00:00.000Z",
      T0,
      sec(60),
    );
    const parsed = new URL(url);
    expect(parsed.searchParams.get("start")).toBe("2026-08-21T10:00:00.000Z");
    expect(parsed.searchParams.get("end")).toBe("2026-08-21T10:01:00.000Z");
    expect(url).not.toContain("+00:00"); // a + would percent-decode to a space
  });

  it("keeps relative URLs relative (same-origin through any proxy, ops-ui.md A1)", () => {
    const url = vodUrlForRange("/streams/cam1/vod.m3u8?start=x&end=y", T0, sec(1));
    expect(url.startsWith("/streams/cam1/vod.m3u8?")).toBe(true);
    expect(url).toContain("start=2026-08-21T10%3A00%3A00.000Z");
  });
});

describe("isValidVodRange", () => {
  it("accepts a span exactly at the 6 h limit and refuses beyond", () => {
    expect(isValidVodRange(0, VOD_MAX_SPAN_MS)).toBe(true);
    expect(isValidVodRange(0, VOD_MAX_SPAN_MS + 1)).toBe(false);
  });

  it("refuses empty and inverted ranges", () => {
    expect(isValidVodRange(5, 5)).toBe(false);
    expect(isValidVodRange(6, 5)).toBe(false);
  });
});

describe("window fraction mapping", () => {
  it("round-trips and clamps", () => {
    expect(windowFraction(sec(0), sec(10), sec(5))).toBe(0.5);
    expect(instantAtFraction(sec(0), sec(10), 0.5)).toBe(sec(5));
    expect(windowFraction(sec(0), sec(10), sec(-5))).toBe(0);
    expect(windowFraction(sec(0), sec(10), sec(15))).toBe(1);
  });
});

describe("recordingBoundaries", () => {
  it("marks the start of every recording after the first", () => {
    expect(recordingBoundaries(SEGMENTS)).toEqual([sec(18)]);
    expect(recordingBoundaries([])).toEqual([]);
  });
});
