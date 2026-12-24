// Timeline math tests (ops-ui.md "Playback timeline"): page merging,
// wall-clock ↔ VOD-media-offset mapping, the VOD span limit (stream/hls.md),
// and which previews and thumbnails are shown.
import { describe, expect, it } from "vitest";

import {
  instantAtFraction,
  instantForMediaOffset,
  isValidVodRange,
  mediaOffsetForInstant,
  mergePages,
  previewTileAt,
  recordingBoundaries,
  spaced,
  windowFraction,
  PREVIEW_REACH_MS,
  VOD_MAX_SPAN_MS,
  type Preview,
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
        recordings: [
          {
            recording_id: "A",
            segments: [
              { started_at: new Date(sec(0)).toISOString(), duration_seconds: 4 },
              { started_at: new Date(sec(4)).toISOString(), duration_seconds: 4 },
            ],
          },
        ],
      },
      {
        recordings: [
          {
            recording_id: "B",
            segments: [{ started_at: new Date(sec(18)).toISOString(), duration_seconds: 4 }],
          },
        ],
      },
    ]);
    expect(merged).toEqual(SEGMENTS);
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

describe("previewTileAt", () => {
  const preview: Preview = {
    id: "p",
    startMs: sec(0),
    endMs: sec(50),
    tiles: { columns: 3, width: 160, height: 90, offsets_ms: [0, 10_000, 20_000, 40_000, 50_000] },
  };

  it("picks the nearest frame and where it is on the sheet", () => {
    expect(previewTileAt([preview], sec(12))).toMatchObject({ column: 1, row: 0, atMs: sec(10) });
    expect(previewTileAt([preview], sec(31))).toMatchObject({ column: 0, row: 1, atMs: sec(40) });
  });

  it("shows no frame from far away", () => {
    expect(previewTileAt([preview], preview.endMs + PREVIEW_REACH_MS)).not.toBeNull();
    expect(previewTileAt([preview], preview.endMs + PREVIEW_REACH_MS + 1)).toBeNull();
    expect(previewTileAt([], sec(0))).toBeNull();
  });
});

describe("spaced", () => {
  it("thins a crowd and keeps order", () => {
    const items = [9, 0, 1, 5, 6].map((s) => ({ startMs: sec(s) }));
    const times = spaced(items, 4000, 10).map((item) => item.startMs);
    expect(times).toEqual([sec(0), sec(5), sec(9)]);
    expect(spaced(items, 0, 2)).toHaveLength(2);
  });
});
