// Pure playback-timeline math (ops-ui.md "Playback timeline"). The server's
// `playbackTimeline` query returns recordings/segments/gaps per page
// (api/graphql.md "Historical playback"); this module merges pages, recomputes
// gaps over the merged rows with the server's own tolerance, and maps between
// wall-clock instants and the VOD playlist's media timeline (which is
// contiguous — gaps are simply absent from the playlist, stream/hls.md).
// Everything here is unit-tested in timeline.test.ts.

/** The server's gap tolerance (api/graphql.md: 1.0 s, absorbing muxer rounding). */
export const GAP_TOLERANCE_MS = 1_000;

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

/** A hole in the footage: `[startMs, endMs)` on the wall-clock axis. */
export interface TimelineGap {
  startMs: number;
  endMs: number;
}

/** The GraphQL `PlaybackTimeline` page shape this module consumes. */
export interface TimelinePage {
  recordings: {
    recordingId: string;
    segments: { startedAt: string; durationSeconds: number }[];
  }[];
  hasMore: boolean;
}

/**
 * Flatten one or more `playbackTimeline` pages into a single chronological
 * segment list. Pages arrive in ascending `started_at` order (the query is
 * `ORDER BY started_at ASC`), so concatenation preserves order; a sort keeps
 * the invariant even if a caller merges pages out of order.
 */
export function mergePages(pages: TimelinePage[]): TimelineSegment[] {
  const segments: TimelineSegment[] = [];
  for (const page of pages) {
    for (const rec of page.recordings) {
      for (const seg of rec.segments) {
        segments.push({
          recordingId: rec.recordingId,
          startMs: Date.parse(seg.startedAt),
          durationMs: seg.durationSeconds * 1000,
        });
      }
    }
  }
  segments.sort((a, b) => a.startMs - b.startMs);
  return segments;
}

/**
 * Compute gaps over a merged segment list, mirroring the server's rule
 * (api/graphql.md "Historical playback" §4): between consecutive segments
 * wherever the hole exceeds the tolerance, plus leading and trailing gaps
 * against the queried window under the same tolerance. An empty window is one
 * gap spanning `[from, to)` — "nothing recorded then" is an answer, not an
 * error.
 */
export function computeGaps(
  segments: TimelineSegment[],
  fromMs: number,
  toMs: number,
  toleranceMs: number = GAP_TOLERANCE_MS,
): TimelineGap[] {
  const first = segments[0];
  if (first === undefined) return [{ startMs: fromMs, endMs: toMs }];
  const gaps: TimelineGap[] = [];
  if (first.startMs - fromMs > toleranceMs) gaps.push({ startMs: fromMs, endMs: first.startMs });
  for (let i = 1; i < segments.length; i++) {
    const prev = segments[i - 1];
    const next = segments[i];
    if (prev === undefined || next === undefined) continue;
    const prevEnd = prev.startMs + prev.durationMs;
    if (next.startMs - prevEnd > toleranceMs) gaps.push({ startMs: prevEnd, endMs: next.startMs });
  }
  const last = segments[segments.length - 1];
  if (last !== undefined) {
    const lastEnd = last.startMs + last.durationMs;
    if (toMs - lastEnd > toleranceMs) gaps.push({ startMs: lastEnd, endMs: toMs });
  }
  return gaps;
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
export function instantForMediaOffset(segments: TimelineSegment[], offsetSeconds: number): number | null {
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
 * Rewrite a `vodPlaylistUrl`'s `start`/`end` query parameters for a
 * sub-range. Values are Z-suffixed RFC 3339 at millisecond precision — never
 * `+00:00`, because a `+` in a query string percent-decodes to a space
 * (api/graphql.md "Historical playback").
 */
export function vodUrlForRange(baseVodUrl: string, fromMs: number, toMs: number): string {
  const url = new URL(baseVodUrl, "http://placeholder.invalid");
  url.searchParams.set("start", new Date(fromMs).toISOString());
  url.searchParams.set("end", new Date(toMs).toISOString());
  // Preserve relative URLs: only prepend the origin when the input had one.
  return baseVodUrl.startsWith("http") ? url.toString() : url.pathname + url.search;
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
