<script lang="ts">
  // Recorded footage (ops-ui.md "Playback timeline"): the timeline of a
  // window of at most 6 hours, the VOD playlist of that window in the player
  // the live view uses, and exporting a part of it. A seek into a hole says
  // so and goes on to the next footage.
  import { onMount, untrack } from "svelte";

  import ExportForm from "../components/ExportForm.svelte";
  import Timeline, { type Thumbnail } from "../components/Timeline.svelte";
  import { api, ok, type Schemas } from "../lib/api";
  import { cameraName } from "../lib/cameras";
  import { clock, toLocalInput } from "../lib/format";
  import { playRecorded } from "../lib/live";
  import { link } from "../lib/router";
  import { Task } from "../lib/task.svelte";
  import {
    instantForMediaOffset,
    mediaOffsetForInstant,
    mergePages,
    type Preview,
    type TimelineSegment,
    VOD_MAX_SPAN_MS,
  } from "../lib/timeline";

  let { cameraId, atMs = null }: { cameraId: string; atMs?: number | null } = $props();

  const MINUTE = 60_000;
  /** Context either side of the moment a link named. */
  const AT_WINDOW_HALF_MS = 30 * MINUTE;
  /** How much before that moment to start playing. */
  const LEAD_MS = 3_000;
  const PAGE_LIMIT = 500;
  /** 6 h of 1 s segments, the shortest there are. */
  const MAX_PAGES = 44;

  // Read once: the link names where to start, and what has been scrubbed to
  // since stands. App.svelte mounts a new view for a new link.
  const seedAtMs = untrack(() => atMs);
  const now = Date.now();
  let fromMs = $state(seedAtMs === null ? now - 60 * MINUTE : seedAtMs - AT_WINDOW_HALF_MS);
  let toMs = $state(seedAtMs === null ? now : Math.min(now, seedAtMs + AT_WINDOW_HALF_MS));
  let fromInput = $state(untrack(() => toLocalInput(fromMs)));
  let toInput = $state(untrack(() => toLocalInput(toMs)));

  let segments = $state.raw<TimelineSegment[]>([]);
  let activity = $state.raw<Schemas["ActivitySeries"] | null>(null);
  let previews = $state.raw<Preview[]>([]);
  let thumbnails = $state.raw<Thumbnail[]>([]);
  let vodUrl: string | null = null;
  let windowError = $state<string | null>(null);
  let gapNotice = $state<string | null>(null);
  let playheadMs = $state<number | null>(null);
  let selection = $state<{ fromMs: number; toMs: number } | null>(null);
  /** The player gave up on the footage; a seek starts it again. */
  let unplayable = $state(false);
  const loading = new Task();

  let video: HTMLVideoElement | undefined = $state();
  let stopPlayer: (() => void) | null = null;
  /** Counts the windows asked for, so an answer about an earlier one is dropped. */
  let asked = 0;

  const params = (from: number, to: number) => ({
    path: { camera_id: cameraId },
    query: { from: new Date(from).toISOString(), to: new Date(to).toISOString() },
  });

  async function load(from: number, to: number, seekTo: number | null): Promise<void> {
    const mine = ++asked;
    gapNotice = null;
    selection = null;
    playheadMs = null;
    [activity, previews, thumbnails] = [null, [], []];
    void decorate(from, to, mine);
    await loading.run(async () => {
      const pages: Schemas["PlaybackTimeline"][] = [];
      for (let page = 0; page < MAX_PAGES; page++) {
        const { path, query } = params(from, to);
        const next = await ok(
          api.GET("/api/cameras/{camera_id}/timeline", {
            params: { path, query: { ...query, limit: PAGE_LIMIT, offset: page * PAGE_LIMIT } },
          }),
        );
        pages.push(next);
        if (!next.has_more) break;
      }
      if (mine !== asked) return;
      [fromMs, toMs] = [from, to];
      segments = mergePages(pages);
      vodUrl = pages[0]?.vod_playlist_url ?? null;
      attachPlayer();
      if (seekTo !== null && segments.length > 0) seek(seekTo);
    });
  }

  /** What the timeline shows besides the footage, each part left out where it cannot be read. */
  async function decorate(from: number, to: number, mine: number): Promise<void> {
    const { path, query } = params(from, to);
    const stills = (kind: Schemas["StillKind"]) =>
      ok(
        api.GET("/api/stills", {
          params: {
            query: {
              camera_id: cameraId,
              kind,
              since: query.from,
              until: query.to,
              limit: PAGE_LIMIT,
            },
          },
        }),
      );
    const [series, sheets, thumbs] = await Promise.allSettled([
      ok(api.GET("/api/cameras/{camera_id}/activity", { params: { path, query } })),
      stills("preview"),
      stills("thumbnail"),
    ]);
    if (mine !== asked) return;
    if (series.status === "fulfilled") activity = series.value;
    if (sheets.status === "fulfilled") {
      previews = sheets.value.flatMap(({ id, started_at, ended_at, tiles }) =>
        tiles ? [{ id, startMs: Date.parse(started_at), endMs: Date.parse(ended_at), tiles }] : [],
      );
    }
    if (thumbs.status === "fulfilled") {
      thumbnails = thumbs.value.map(({ id, started_at, label }) => ({
        id,
        startMs: Date.parse(started_at),
        label: label ?? null,
      }));
    }
  }

  function show(from: number, to: number) {
    fromInput = toLocalInput(from);
    toInput = toLocalInput(to);
    windowError = null;
    void load(from, to, null);
  }

  function applyWindow(event: SubmitEvent) {
    event.preventDefault();
    const [from, to] = [Date.parse(fromInput), Date.parse(toInput)];
    if (!(from < to)) {
      windowError = "The start must be before the end.";
      return;
    }
    if (to - from > VOD_MAX_SPAN_MS) {
      windowError = "At most 6 hours can be shown at once.";
      return;
    }
    show(from, to);
  }

  /** The window as long as it is, moved by its own length. */
  function shift(direction: 1 | -1) {
    const span = (toMs - fromMs) * direction;
    show(fromMs + span, toMs + span);
  }

  function attachPlayer() {
    if (!video || vodUrl === null) return;
    stopPlayer?.();
    stopPlayer = null;
    unplayable = false;
    if (segments.length === 0) return;
    stopPlayer = playRecorded(video, cameraId, vodUrl, () => (unplayable = true));
  }

  function seek(instantMs: number) {
    if (!video || segments.length === 0) return;
    if (unplayable) attachPlayer();
    const { offsetSeconds, inGap } = mediaOffsetForInstant(segments, instantMs);
    gapNotice = inGap ? `No footage at ${clock(instantMs)}; this is the nearest.` : null;
    video.currentTime = offsetSeconds;
    void video.play().catch(() => {
      /* autoplay policies may refuse; the operator presses play */
    });
    playheadMs = inGap ? (instantForMediaOffset(segments, offsetSeconds) ?? instantMs) : instantMs;
  }

  function ontimeupdate() {
    if (video && segments.length > 0) {
      playheadMs = instantForMediaOffset(segments, video.currentTime);
    }
  }

  onMount(() => {
    void load(fromMs, toMs, seedAtMs === null ? null : seedAtMs - LEAD_MS);
    return () => {
      asked++;
      stopPlayer?.();
    };
  });
</script>

<div class="page">
  <h1>Playback of {$cameraName(cameraId)}</h1>
  <p><a href={`/ui/cameras/${cameraId}`} onclick={link}>See it live</a></p>

  <form class="row" onsubmit={applyWindow}>
    <label class="check">
      From <input type="datetime-local" bind:value={fromInput} required />
    </label>
    <label class="check">
      to <input type="datetime-local" bind:value={toInput} required />
    </label>
    <button disabled={loading.busy}>Show</button>
    <button type="button" onclick={() => shift(-1)} disabled={loading.busy}>Earlier</button>
    <button type="button" onclick={() => shift(1)} disabled={loading.busy}>Later</button>
    {#each [{ label: "15 min", minutes: 15 }, { label: "1 h", minutes: 60 }, { label: "6 h", minutes: 360 }] as { label, minutes } (label)}
      <button
        type="button"
        aria-label={`The last ${label}`}
        onclick={() => show(Date.now() - minutes * MINUTE, Date.now())}
        disabled={loading.busy}
      >
        {label}
      </button>
    {/each}
  </form>
  {#if windowError !== null}<p class="error" role="alert">{windowError}</p>{/if}
  {#if loading.error !== null}<p class="error" role="alert">{loading.error}</p>{/if}

  <!-- svelte-ignore a11y_media_has_caption -- surveillance footage carries no captions -->
  <video
    bind:this={video}
    controls
    playsinline
    aria-label={`Footage of ${$cameraName(cameraId)}`}
    {ontimeupdate}
  ></video>
  {#if unplayable}
    <p class="error" role="alert">This footage could not be loaded. Seek to try again.</p>
  {/if}
  {#if gapNotice !== null}<p class="warn" role="status">{gapNotice}</p>{/if}
  {#if loading.busy}
    <p class="dim" role="status">Loading…</p>
  {:else if segments.length === 0 && loading.error === null}
    <p class="dim" role="status">Nothing was recorded in this window.</p>
  {/if}

  <Timeline
    {fromMs}
    {toMs}
    {segments}
    {activity}
    {previews}
    {thumbnails}
    {playheadMs}
    {selection}
    onSeek={seek}
    onSelect={(range) => (selection = range)}
  />
  <ExportForm {cameraId} {fromMs} {toMs} {playheadMs} bind:selection />
</div>

<style>
  video {
    width: 100%;
    max-width: 64rem;
    aspect-ratio: 16/9;
    background: #000;
    border-radius: 6px;
  }
</style>
