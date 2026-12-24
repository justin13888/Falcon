<script lang="ts">
  // The scrub bar (ops-ui.md "Playback timeline"): footage as bars, how much
  // moved and what was seen above it, a preview of the moment pointed at, and
  // thumbnails of what happened below. A hole means "no footage", not "a
  // fault". Click to seek, drag to select a range; with the keyboard the
  // arrow keys seek. All geometry is SVG presentation attributes, as the CSP
  // allows no style attribute.
  import type { Schemas } from "../lib/api";
  import { clock, dateTime, words } from "../lib/format";
  import { stillPath } from "../lib/images";
  import {
    instantAtFraction,
    type Preview,
    previewTileAt,
    recordingBoundaries,
    spaced,
    type TimelineSegment,
    windowFraction,
  } from "../lib/timeline";
  import ApiImage from "./ApiImage.svelte";
  import PreviewFrame from "./PreviewFrame.svelte";

  export interface Thumbnail {
    id: string;
    startMs: number;
    label: string | null;
  }

  let {
    fromMs,
    toMs,
    segments,
    activity,
    previews,
    thumbnails,
    playheadMs,
    selection,
    onSeek,
    onSelect,
  }: {
    fromMs: number;
    toMs: number;
    segments: TimelineSegment[];
    activity: Schemas["ActivitySeries"] | null;
    previews: Preview[];
    thumbnails: Thumbnail[];
    playheadMs: number | null;
    selection: { fromMs: number; toMs: number } | null;
    onSeek: (instantMs: number) => void;
    onSelect: (selection: { fromMs: number; toMs: number } | null) => void;
  } = $props();

  // viewBox is 1000 wide; preserveAspectRatio="none" stretches it to the
  // container, so x-coordinates are just window fractions * 1000.
  const W = 1000;
  const H = 80;
  const STRIP = 30;

  const x = (t: number) => windowFraction(fromMs, toMs, t) * W;

  let svg: SVGSVGElement | undefined = $state();
  let dragStartMs: number | null = null;
  let dragging = false;
  let pointedMs = $state<number | null>(null);
  /** Pixels across the bar the pointer is, for placing the preview. */
  let pointedPx = $state(0);
  let width = $state(1000);

  const tile = $derived(pointedMs === null ? null : previewTileAt(previews, pointedMs));
  const strip = $derived(spaced(thumbnails, (toMs - fromMs) / 24, 24));
  const boundaries = $derived(recordingBoundaries(segments));

  function instantAt(event: PointerEvent): number {
    const rect = svg?.getBoundingClientRect();
    if (!rect || rect.width === 0) return fromMs;
    return instantAtFraction(fromMs, toMs, (event.clientX - rect.left) / rect.width);
  }

  function onpointerdown(event: PointerEvent) {
    dragStartMs = instantAt(event);
    dragging = false;
    svg?.setPointerCapture(event.pointerId);
  }

  function onpointermove(event: PointerEvent) {
    const now = instantAt(event);
    pointedMs = now;
    pointedPx = windowFraction(fromMs, toMs, now) * width;
    if (dragStartMs === null) return;
    // A few pixels of jitter is a click; beyond that it is a range drag.
    if (!dragging && Math.abs(x(now) - x(dragStartMs)) < 4) return;
    dragging = true;
    onSelect({ fromMs: Math.min(dragStartMs, now), toMs: Math.max(dragStartMs, now) });
  }

  function onpointerup(event: PointerEvent) {
    if (dragStartMs !== null && !dragging) {
      onSelect(null);
      onSeek(instantAt(event));
    }
    dragStartMs = null;
    dragging = false;
    if (event.pointerType !== "mouse") pointedMs = null;
  }

  function onkeydown(event: KeyboardEvent) {
    const at = playheadMs ?? fromMs;
    const page = (toMs - fromMs) / 10;
    const targets: Record<string, number> = {
      ArrowLeft: at - 5_000,
      ArrowRight: at + 5_000,
      PageDown: at - page,
      PageUp: at + page,
      Home: fromMs,
      End: toMs,
    };
    const target = targets[event.key];
    if (target === undefined) return;
    event.preventDefault();
    onSeek(Math.min(toMs, Math.max(fromMs, target)));
  }
</script>

<div class="timeline" bind:clientWidth={width}>
  <div class="preview" aria-hidden="true">
    {#if pointedMs !== null}
      <PreviewFrame {tile} caption={clock(pointedMs)} centre={pointedPx} {width} />
    {/if}
  </div>
  <svg
    bind:this={svg}
    viewBox="0 0 {W} {H}"
    preserveAspectRatio="none"
    role="slider"
    aria-label="Playback position"
    aria-valuemin={fromMs}
    aria-valuemax={toMs}
    aria-valuenow={playheadMs ?? fromMs}
    aria-valuetext={dateTime(playheadMs ?? fromMs)}
    tabindex="0"
    {onpointerdown}
    {onpointermove}
    {onpointerup}
    onpointerleave={() => (pointedMs = null)}
    {onkeydown}
  >
    <rect width={W} height={H} fill="#0d1116" />
    {#each activity?.buckets ?? [] as bucket (bucket.started_at)}
      {@const start = Date.parse(bucket.started_at)}
      {@const end = start + (activity?.bucket_seconds ?? 0) * 1000}
      <!-- A square root, so that a person far away still shows. -->
      {@const height = Math.sqrt(bucket.motion_area) * STRIP}
      <rect
        x={x(start)}
        y={STRIP - height}
        width={Math.max(0.5, x(end) - x(start))}
        {height}
        fill={bucket.labels.length > 0 ? "#dcae58" : "#5b7f9c"}
      />
    {/each}
    {#each segments as segment (segment.startMs)}
      <rect
        x={x(segment.startMs)}
        y={STRIP + 6}
        width={Math.max(0.5, x(segment.startMs + segment.durationMs) - x(segment.startMs))}
        height={H - STRIP - 12}
        fill="#2f6f9f"
      />
    {/each}
    {#each boundaries as boundary (boundary)}
      <line
        x1={x(boundary)}
        y1={STRIP}
        x2={x(boundary)}
        y2={H}
        stroke="#d7dde3"
        stroke-dasharray="3,3"
        vector-effect="non-scaling-stroke"
      />
    {/each}
    {#if selection !== null}
      <rect
        x={x(selection.fromMs)}
        width={Math.max(0, x(selection.toMs) - x(selection.fromMs))}
        height={H}
        fill="#dcae58"
        fill-opacity="0.25"
        stroke="#dcae58"
        vector-effect="non-scaling-stroke"
      />
    {/if}
    {#if playheadMs !== null}
      <line
        x1={x(playheadMs)}
        y1="0"
        x2={x(playheadMs)}
        y2={H}
        stroke="#ef7d7d"
        stroke-width="2"
        vector-effect="non-scaling-stroke"
      />
    {/if}
  </svg>
  <div class="row dim labels">
    <span>{dateTime(fromMs)}</span>
    <span class="spread">{dateTime(toMs)}</span>
  </div>
  {#if strip.length > 0}
    <ul class="plain strip" aria-label="What happened">
      {#each strip as thumbnail (thumbnail.id)}
        <li>
          <button onclick={() => onSeek(thumbnail.startMs)}>
            <ApiImage path={stillPath(thumbnail.id)} alt="" />
            {thumbnail.label === null ? "" : words(thumbnail.label)}
            {clock(thumbnail.startMs)}
          </button>
        </li>
      {/each}
    </ul>
  {/if}
</div>

<style>
  .timeline {
    position: relative;
    min-width: 0;
  }
  .preview {
    position: absolute;
    left: 0;
    right: 0;
    bottom: 100%;
    pointer-events: none;
    z-index: 1;
  }
  svg {
    display: block;
    width: 100%;
    height: 80px;
    border-radius: 4px;
    cursor: crosshair;
    touch-action: pan-y;
  }
  .labels {
    font-size: 0.85em;
    padding-top: 0.2rem;
  }
  .strip {
    display: flex;
    gap: 0.5rem;
    overflow-x: auto;
    padding: 0.5rem 0;
  }
  .strip button {
    width: 8rem;
    padding: 0 0 0.25rem;
    border-color: var(--line);
    overflow: hidden;
    color: var(--text);
    font-size: 0.85em;
  }
  .strip button:hover:enabled {
    background: var(--line);
    color: var(--text);
  }
</style>
