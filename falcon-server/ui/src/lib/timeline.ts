// Pure playback-timeline math (ops-ui.md "Playback timeline"). The server's
// `GET /api/cameras/{id}/timeline` returns recordings, segments and gaps per
// page; this module merges pages and maps between
// wall-clock instants and the VOD playlist's media timeline (which is
// contiguous — gaps are simply absent from the playlist, stream/hls.md).
// Everything here is unit-tested in timeline.test.ts.

/** The VOD route's maximum span (stream/hls.md: `VOD_MAX_SPAN_SECONDS = 21_600`). */
export const VOD_MAX_SPAN_MS = 21_600_000;

/** One segment on the wall-clock axis, flattened out of its recording. */
export interface TimelineSegment {
  recordingId: string;
  /** Wall-clock start, epoch ms. */
  startMs: number;
  /** Media duration, ms. */
  durationMs: number;
}

/** What of a `PlaybackTimeline` page this module consumes. */
export interface TimelinePage {
  recordings: {
    recording_id: string;
    segments: { started_at: string; duration_seconds: number }[];
  }[];
}

/**
 * Flatten one or more timeline pages into a single chronological
 * segment list. Pages arrive in ascending `started_at` order, so concatenation preserves order; a sort keeps
 * the invariant even if a caller merges pages out of order.
 */
export function mergePages(pages: TimelinePage[]): TimelineSegment[] {
  const segments: TimelineSegment[] = [];
  for (const page of pages) {
    for (const rec of page.recordings) {
      for (const seg of rec.segments) {
        segments.push({
          recordingId: rec.recording_id,
          startMs: Date.parse(seg.started_at),
          durationMs: seg.duration_seconds * 1000,
        });
      }
    }
  }
  segments.sort((a, b) => a.startMs - b.startMs);
  return segments;
}

/** Result of mapping a wall-clock instant onto the VOD media timeline. */
export interface MediaSeek {
  /** Seconds into the VOD playlist's contiguous media timeline. */
  offsetSeconds: number;
  /** True when the instant fell in a hole — the offset is the next footage. */
  inGap: boolean;
}

/**
 * Map a wall-clock instant to a media offset in the VOD playlist built over
 * these segments. The playlist concatenates segments with gaps absent
 * (stream/hls.md), so the media timeline is the running sum of durations. An
 * instant inside a hole seeks to the start of the next segment — a gap
 * indicator, not an error (ops-ui.md); an instant past all footage seeks to
 * the end.
 */
export function mediaOffsetForInstant(segments: TimelineSegment[], instantMs: number): MediaSeek {
  let accumulated = 0;
  for (const seg of segments) {
    const end = seg.startMs + seg.durationMs;
    if (instantMs < seg.startMs) {
      return { offsetSeconds: accumulated / 1000, inGap: true };
    }
    if (instantMs < end) {
      return { offsetSeconds: (accumulated + (instantMs - seg.startMs)) / 1000, inGap: false };
    }
    accumulated += seg.durationMs;
  }
  return { offsetSeconds: accumulated / 1000, inGap: segments.length > 0 };
}

/**
 * Inverse of [`mediaOffsetForInstant`]: map the player's media position back
 * to a wall-clock instant for the playhead marker. Positions beyond the last
 * segment clamp to its end.
 */
export function instantForMediaOffset(
  segments: TimelineSegment[],
  offsetSeconds: number,
): number | null {
  let remaining = offsetSeconds * 1000;
  let lastEnd: number | null = null;
  for (const seg of segments) {
    if (remaining <= seg.durationMs) return seg.startMs + remaining;
    remaining -= seg.durationMs;
    lastEnd = seg.startMs + seg.durationMs;
  }
  return lastEnd;
}

/**
 * Is `[fromMs, toMs)` an exportable VOD range? Mirrors the route's limits
 * client-side so the operator never discovers them as a server error
 * (ops-ui.md "Playback timeline"): non-empty, and at most `VOD_MAX_SPAN_MS`
 * (a span exactly at the limit is accepted, stream/hls.md).
 */
export function isValidVodRange(fromMs: number, toMs: number): boolean {
  return fromMs < toMs && toMs - fromMs <= VOD_MAX_SPAN_MS;
}

/** Fraction of the window `[fromMs, toMs)` at instant `t`, clamped to [0, 1]. */
export function windowFraction(fromMs: number, toMs: number, t: number): number {
  if (toMs <= fromMs) return 0;
  return Math.min(1, Math.max(0, (t - fromMs) / (toMs - fromMs)));
}

/** Instant at fraction `frac` of the window `[fromMs, toMs)`. */
export function instantAtFraction(fromMs: number, toMs: number, frac: number): number {
  return fromMs + Math.min(1, Math.max(0, frac)) * (toMs - fromMs);
}

/** First-appearance recording boundaries: the start instant of every recording after the first. */
export function recordingBoundaries(segments: TimelineSegment[]): number[] {
  const boundaries: number[] = [];
  let current: string | null = null;
  for (const seg of segments) {
    if (current !== null && seg.recordingId !== current) boundaries.push(seg.startMs);
    current = seg.recordingId;
  }
  return boundaries;
}

/** A preview still: a sheet of small frames of `[started_at, ended_at]`. */
export interface Preview {
  id: string;
  startMs: number;
  endMs: number;
  tiles: { columns: number; width: number; height: number; offsets_ms: number[] };
}

/** One frame of a preview sheet. */
export interface PreviewTile {
  preview: Preview;
  column: number;
  row: number;
  atMs: number;
}

/** A frame further than this from the instant asked for would mislead. */
export const PREVIEW_REACH_MS = 60_000;

/** The preview frame nearest `instantMs`, or null where there is none near. */
export function previewTileAt(previews: Preview[], instantMs: number): PreviewTile | null {
  let best: PreviewTile | null = null;
  let distance = PREVIEW_REACH_MS;
  for (const preview of previews) {
    if (instantMs < preview.startMs - distance || instantMs > preview.endMs + distance) continue;
    for (const [index, offset] of preview.tiles.offsets_ms.entries()) {
      const atMs = preview.startMs + offset;
      if (Math.abs(atMs - instantMs) > distance) continue;
      distance = Math.abs(atMs - instantMs);
      const { columns } = preview.tiles;
      best = { preview, column: index % columns, row: Math.floor(index / columns), atMs };
    }
  }
  return best;
}

/**
 * At most `most` of `items`, no two nearer than `apartMs`, the earliest of a crowd kept: what a
 * strip of thumbnails has room for.
 */
export function spaced<T extends { startMs: number }>(
  items: T[],
  apartMs: number,
  most: number,
): T[] {
  const kept: T[] = [];
  let last = Number.NEGATIVE_INFINITY;
  for (const item of [...items].sort((a, b) => a.startMs - b.startMs)) {
    if (item.startMs - last < apartMs) continue;
    kept.push(item);
    last = item.startMs;
    if (kept.length === most) break;
  }
  return kept;
}
