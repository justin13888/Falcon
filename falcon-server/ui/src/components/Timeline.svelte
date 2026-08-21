<script lang="ts">
  // The scrub bar (ops-ui.md "Playback timeline"): one SVG drawn from the
  // merged `playbackTimeline` data. Footage renders as bars, holes stay
  // background (a hole means "no footage", not "a fault" — untyped by design,
  // api/graphql.md D6), recording boundaries render as separators. Click =
  // seek; drag = select a range for export. All geometry is SVG presentation
  // attributes — the CSP has no unsafe-inline for style attributes.
  import {
    instantAtFraction,
    recordingBoundaries,
    windowFraction,
    type TimelineGap,
    type TimelineSegment,
  } from "../lib/timeline";

  let {
    fromMs,
    toMs,
    segments,
    gaps,
    playheadMs,
    selection,
    onSeek,
    onSelect,
  }: {
    fromMs: number;
    toMs: number;
    segments: TimelineSegment[];
    gaps: TimelineGap[];
    playheadMs: number | null;
    selection: { fromMs: number; toMs: number } | null;
    onSeek: (instantMs: number) => void;
    onSelect: (selection: { fromMs: number; toMs: number } | null) => void;
  } = $props();

  // viewBox is 1000 wide; preserveAspectRatio="none" stretches it to the
  // container, so x-coordinates are just window fractions * 1000.
  const W = 1000;
  const H = 56;

  const x = (t: number) => windowFraction(fromMs, toMs, t) * W;

  let svg: SVGSVGElement | undefined = $state();
  let dragStartMs: number | null = null;
  let dragging = $state(false);

  function instantAt(clientX: number): number {
    const rect = svg?.getBoundingClientRect();
    if (!rect || rect.width === 0) return fromMs;
    return instantAtFraction(fromMs, toMs, (clientX - rect.left) / rect.width);
  }

  function onPointerDown(e: PointerEvent) {
    dragStartMs = instantAt(e.clientX);
    dragging = false;
    svg?.setPointerCapture(e.pointerId);
  }

  function onPointerMove(e: PointerEvent) {
    if (dragStartMs === null) return;
    const now = instantAt(e.clientX);
    // A few pixels of jitter is a click; beyond that it is a range drag.
    if (!dragging && Math.abs(x(now) - x(dragStartMs)) < 4) return;
    dragging = true;
    onSelect({ fromMs: Math.min(dragStartMs, now), toMs: Math.max(dragStartMs, now) });
  }

  function onPointerUp(e: PointerEvent) {
    if (dragStartMs === null) return;
    if (!dragging) {
      onSelect(null);
      onSeek(instantAt(e.clientX));
    }
    dragStartMs = null;
    dragging = false;
  }

  const boundaries = $derived(recordingBoundaries(segments));
</script>

<div class="timeline">
  <svg
    bind:this={svg}
    viewBox="0 0 {W} {H}"
    preserveAspectRatio="none"
    role="slider"
    aria-label="playback timeline"
    aria-valuemin={fromMs}
    aria-valuemax={toMs}
    aria-valuenow={playheadMs ?? fromMs}
    tabindex="0"
    onpointerdown={onPointerDown}
    onpointermove={onPointerMove}
    onpointerup={onPointerUp}
  >
    <!-- background = absence of footage -->
    <rect x="0" y="0" width={W} height={H} fill="#141a20" />
    {#each gaps as gap, i (i)}
      <rect
        x={x(gap.startMs)}
        y="0"
        width={Math.max(0, x(gap.endMs) - x(gap.startMs))}
        height={H}
        fill="#0d1116"
      />
    {/each}
    {#each segments as seg, i (i)}
      <rect
        x={x(seg.startMs)}
        y="10"
        width={Math.max(1, x(seg.startMs + seg.durationMs) - x(seg.startMs))}
        height={H - 20}
        fill="#2f6f9f"
      />
    {/each}
    {#each boundaries as b, i (i)}
      <line x1={x(b)} y1="4" x2={x(b)} y2={H - 4} stroke="#d7dde3" stroke-width="1" stroke-dasharray="3,3" vector-effect="non-scaling-stroke" />
    {/each}
    {#if selection !== null}
      <rect
        x={x(selection.fromMs)}
        y="0"
        width={Math.max(0, x(selection.toMs) - x(selection.fromMs))}
        height={H}
        fill="#d9a94f"
        fill-opacity="0.25"
        stroke="#d9a94f"
        vector-effect="non-scaling-stroke"
      />
    {/if}
    {#if playheadMs !== null}
      <line x1={x(playheadMs)} y1="0" x2={x(playheadMs)} y2={H} stroke="#d95c5c" stroke-width="2" vector-effect="non-scaling-stroke" />
    {/if}
  </svg>
  <div class="labels dim">
    <span>{new Date(fromMs).toLocaleString()}</span>
    <span>{new Date(toMs).toLocaleString()}</span>
  </div>
</div>

<style>
  .timeline {
    width: 100%;
  }
  svg {
    display: block;
    width: 100%;
    height: 56px;
    border-radius: 4px;
    cursor: crosshair;
    touch-action: none;
  }
  .labels {
    display: flex;
    justify-content: space-between;
    font-size: 0.85em;
    padding-top: 0.15rem;
    font-variant-numeric: tabular-nums;
  }
</style>
