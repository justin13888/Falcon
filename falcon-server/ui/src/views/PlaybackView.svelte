<script lang="ts">
  // Historical playback (ops-ui.md "Playback timeline", S72): the scrub bar
  // is drawn from `playbackTimeline` (paged through the shared limit/offset
  // policy, api/graphql.md D7), seeking loads the window's time-range VOD
  // playlist (`vodPlaylistUrl` → /streams/{id}/vod.m3u8?start=&end=,
  // stream/hls.md) into the same hls.js player the live grid uses, a seek
  // into a hole shows a gap indicator — never an error — and range export is
  // a URL the operator can open or copy, with a stream token issued as they
  // do: the one the timeline came with lasts minutes. The 6 h
  // `VOD_MAX_SPAN` is enforced client-side so the limit never surfaces as a
  // server error mid-export.
  import { onMount, untrack } from "svelte";

  import { gql } from "../lib/graphql";
  import { freshVodUrl, playRecorded } from "../lib/live";
  import {
    computeGaps,
    instantForMediaOffset,
    isValidVodRange,
    mediaOffsetForInstant,
    mergePages,
    vodUrlForRange,
    VOD_MAX_SPAN_MS,
    type TimelineGap,
    type TimelinePage,
    type TimelineSegment,
  } from "../lib/timeline";
  import Timeline from "../components/Timeline.svelte";

  let { cameraId, atMs = null }: { cameraId: string; atMs?: number | null } = $props();

  /**
   * When an event feed linked here with `?at=`, open a window centred on
   * that instant instead of the last hour, and drop the playhead on it.
   * Half an hour either side is wide enough to see context around the
   * event and far short of the 6 h VOD span cap.
   */
  const AT_WINDOW_HALF_MS = 30 * 60 * 1000;

  // Read once, deliberately. `at` seeds the initial window and playhead; it
  // must not fight the window picker afterwards, so a later prop change is
  // not meant to reset what the operator has since scrubbed to. `untrack`
  // states that intent rather than leaving it to a lint suppression.
  const seedAtMs = untrack(() => atMs);
  const seedFrom = seedAtMs === null ? Date.now() - 60 * 60 * 1000 : seedAtMs - AT_WINDOW_HALF_MS;
  const seedTo = seedAtMs === null ? Date.now() : seedAtMs + AT_WINDOW_HALF_MS;

  const PAGE_LIMIT = 500;
  /** 6 h at the fastest plausible cadence still fits well under this. */
  const MAX_PAGES = 48;

  let cameraName = $state<string | null>(null);
  let fromMs = $state(seedFrom);
  let toMs = $state(seedTo);
  let segments = $state<TimelineSegment[]>([]);
  let gaps = $state<TimelineGap[]>([]);
  let vodUrl = $state<string | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let gapNotice = $state<string | null>(null);
  let playheadMs = $state<number | null>(seedAtMs);
  let selection = $state<{ fromMs: number; toMs: number } | null>(null);
  let copied = $state(false);
  let exportError = $state<string | null>(null);
  /** The player gave up on the footage; a seek starts it again. */
  let unplayable = $state(false);

  // Window picker (datetime-local works in local time).
  let fromInput = $state(toLocalInput(seedFrom));
  let toInput = $state(toLocalInput(seedTo));
  let windowError = $state<string | null>(null);

  let video: HTMLVideoElement | undefined = $state();
  let stopPlayer: (() => void) | null = null;

  function toLocalInput(ms: number): string {
    const d = new Date(ms);
    const pad = (n: number) => String(n).padStart(2, "0");
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
  }

  interface TimelineResponse extends TimelinePage {
    vodPlaylistUrl: string;
  }

  async function load(from: number, to: number): Promise<void> {
    loading = true;
    error = null;
    gapNotice = null;
    selection = null;
    playheadMs = null;
    try {
      const pages: TimelinePage[] = [];
      let url: string | null = null;
      for (let page = 0; page < MAX_PAGES; page++) {
        const data = await gql<{ playbackTimeline: TimelineResponse }>(
          `query ($id: ID!, $from: DateTime!, $to: DateTime!, $limit: Int, $offset: Int) {
            playbackTimeline(cameraId: $id, from: $from, to: $to, limit: $limit, offset: $offset) {
              vodPlaylistUrl
              hasMore
              recordings { recordingId segments { startedAt durationSeconds } }
            }
          }`,
          {
            id: cameraId,
            from: new Date(from).toISOString(),
            to: new Date(to).toISOString(),
            limit: PAGE_LIMIT,
            offset: page * PAGE_LIMIT,
          },
        );
        pages.push(data.playbackTimeline);
        url ??= data.playbackTimeline.vodPlaylistUrl;
        if (!data.playbackTimeline.hasMore) break;
      }
      fromMs = from;
      toMs = to;
      segments = mergePages(pages);
      // Gaps are recomputed over the merged pages with the server's own
      // tolerance (timeline.ts) — per-page server gaps would double-count
      // page seams once more than one page is merged.
      gaps = computeGaps(segments, from, to);
      vodUrl = url;
      attachPlayer();
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      loading = false;
    }
  }

  function applyWindow() {
    const from = Date.parse(fromInput);
    const to = Date.parse(toInput);
    if (Number.isNaN(from) || Number.isNaN(to) || from >= to) {
      windowError = "invalid range: from must be before to";
      return;
    }
    if (to - from > VOD_MAX_SPAN_MS) {
      // The VOD route's pinned maximum span (stream/hls.md); a longer export
      // is walked as consecutive in-bound windows instead.
      windowError = "window exceeds the 6 hour VOD maximum span — narrow it";
      return;
    }
    windowError = null;
    void load(from, to);
  }

  function preset(minutes: number) {
    const to = Date.now();
    const from = to - minutes * 60 * 1000;
    fromInput = toLocalInput(from);
    toInput = toLocalInput(to);
    windowError = null;
    void load(from, to);
  }

  function attachPlayer() {
    if (!video || vodUrl === null) return;
    stopPlayer?.();
    unplayable = false;
    stopPlayer = playRecorded(video, cameraId, vodUrl, () => (unplayable = true));
  }

  function seek(instantMs: number) {
    if (!video) return;
    if (unplayable) attachPlayer();
    const { offsetSeconds, inGap } = mediaOffsetForInstant(segments, instantMs);
    gapNotice = inGap
      ? `no footage at ${new Date(instantMs).toLocaleTimeString()} — jumped to the next footage`
      : null;
    video.currentTime = offsetSeconds;
    void video.play().catch(() => {
      /* autoplay policies may refuse; the operator presses play */
    });
    playheadMs = inGap ? (instantForMediaOffset(segments, offsetSeconds) ?? instantMs) : instantMs;
  }

  function onTimeUpdate() {
    if (!video) return;
    playheadMs = instantForMediaOffset(segments, video.currentTime);
  }

  const exportUrl = $derived(
    selection !== null && vodUrl !== null && isValidVodRange(selection.fromMs, selection.toMs)
      ? vodUrlForRange(vodUrl, selection.fromMs, selection.toMs)
      : null,
  );
  const selectionTooLong = $derived(
    selection !== null && selection.toMs - selection.fromMs > VOD_MAX_SPAN_MS,
  );

  const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

  async function openExport() {
    if (exportUrl === null) return;
    exportError = null;
    // Opened before the token is asked for: browsers block a tab opened
    // once the click is over.
    const tab = window.open("", "_blank");
    if (tab === null) {
      exportError = "the browser blocked the new tab";
      return;
    }
    tab.opener = null;
    try {
      const url = await freshVodUrl(cameraId, exportUrl);
      tab.location.replace(new URL(url, location.origin).toString());
    } catch (e) {
      tab.close();
      exportError = message(e);
    }
  }

  async function copyExportUrl() {
    if (exportUrl === null) return;
    exportError = null;
    try {
      const url = await freshVodUrl(cameraId, exportUrl);
      await navigator.clipboard.writeText(new URL(url, location.origin).toString());
      copied = true;
      setTimeout(() => (copied = false), 1500);
    } catch (e) {
      exportError = message(e);
    }
  }

  onMount(() => {
    void gql<{ camera: { name: string } | null }>("query ($id: ID!) { camera(id: $id) { name } }", {
      id: cameraId,
    })
      .then((data) => (cameraName = data.camera?.name ?? null))
      .catch(() => {});
    void load(fromMs, toMs);
    return () => stopPlayer?.();
  });
</script>

<section>
  <h2>Playback <span class="dim">{cameraName ?? cameraId.slice(0, 8)}</span></h2>

  <div class="window">
    <label>from <input type="datetime-local" bind:value={fromInput} /></label>
    <label>to <input type="datetime-local" bind:value={toInput} /></label>
    <button onclick={applyWindow} disabled={loading}>apply</button>
    <span class="presets">
      <button onclick={() => preset(15)} disabled={loading}>15 m</button>
      <button onclick={() => preset(60)} disabled={loading}>1 h</button>
      <button onclick={() => preset(360)} disabled={loading}>6 h</button>
    </span>
    {#if windowError !== null}<span class="error">{windowError}</span>{/if}
  </div>

  {#if error !== null}
    <p class="error">{error}</p>
  {:else}
    <!-- svelte-ignore a11y_media_has_caption -- surveillance footage carries no captions -->
    <video bind:this={video} controls playsinline ontimeupdate={onTimeUpdate}></video>
    {#if unplayable}
      <p class="error">this footage could not be loaded — seek to try again</p>
    {/if}
    {#if gapNotice !== null}
      <p class="gap-notice">{gapNotice}</p>
    {/if}
    <Timeline
      {fromMs}
      {toMs}
      {segments}
      {gaps}
      {playheadMs}
      {selection}
      onSeek={seek}
      onSelect={(s) => (selection = s)}
    />
    {#if loading}
      <p class="dim">loading timeline…</p>
    {:else if segments.length === 0}
      <p class="dim">no footage in this window — nothing was recorded then</p>
    {/if}
    {#if selection !== null}
      <div class="export">
        <span class="dim">
          {new Date(selection.fromMs).toLocaleTimeString()} – {new Date(selection.toMs).toLocaleTimeString()}
        </span>
        {#if selectionTooLong}
          <span class="error">selection exceeds the 6 hour VOD maximum span</span>
        {:else if exportUrl !== null}
          <button onclick={() => void openExport()}>open VOD playlist</button>
          <button onclick={() => void copyExportUrl()}>{copied ? "copied" : "copy link"}</button>
        {/if}
        <button onclick={() => (selection = null)}>clear</button>
        {#if exportError !== null}<span class="error">{exportError}</span>{/if}
      </div>
    {:else}
      <p class="dim hint">click the bar to seek; drag to select a range for export</p>
    {/if}
  {/if}
</section>

<style>
  .window {
    display: flex;
    gap: 0.6rem;
    align-items: center;
    flex-wrap: wrap;
    margin-bottom: 0.75rem;
  }
  .window label {
    display: flex;
    gap: 0.3rem;
    align-items: center;
    color: var(--dim);
  }
  input[type="datetime-local"] {
    background: var(--panel);
    color: var(--text);
    border: 1px solid var(--dim);
    border-radius: 4px;
    padding: 0.2rem 0.4rem;
    font: inherit;
  }
  button {
    background: none;
    border: 1px solid var(--accent);
    color: var(--accent);
    border-radius: 4px;
    padding: 0.2rem 0.7rem;
    font: inherit;
    cursor: pointer;
  }
  button:hover:enabled {
    background: var(--accent);
    color: var(--bg);
  }
  button:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .presets {
    display: flex;
    gap: 0.3rem;
  }
  video {
    width: 100%;
    max-width: 64rem;
    aspect-ratio: 16/9;
    background: #000;
    display: block;
    border-radius: 6px;
    margin-bottom: 0.6rem;
  }
  .gap-notice {
    color: var(--warn);
    margin: 0 0 0.5rem;
  }
  .export {
    display: flex;
    gap: 0.7rem;
    align-items: center;
    margin-top: 0.5rem;
    flex-wrap: wrap;
  }
  .hint {
    margin-top: 0.4rem;
  }
</style>
