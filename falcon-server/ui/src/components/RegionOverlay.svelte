<script lang="ts">
  // Polygons drawn over a camera's picture, the chosen kind of them editable.
  // With a pointer: click to place vertices, click near the first to close,
  // drag to move. With a keyboard: every vertex takes focus, the arrow keys
  // move it and Delete removes it.
  import {
    clamp01,
    closesPolygon,
    type EditableMask,
    type Point,
    polygonPoints,
    toNormalized,
    zoneColor,
  } from "../lib/zones";

  let {
    regions,
    others,
    label,
    onadd,
    onmove,
    onremove,
  }: {
    regions: EditableMask[];
    /** Shown for reference only. */
    others: EditableMask[];
    label: string;
    onadd: (polygon: Point[]) => void;
    onmove: (region: number, vertex: number, to: Point) => void;
    onremove: (region: number, vertex: number) => void;
  } = $props();

  // 16:9 like the player; only for drawing, as polygons stay normalized.
  const W = 160;
  const H = 90;
  const NUDGE = 0.01;

  let svg: SVGSVGElement | undefined = $state();
  let drawing = $state<Point[]>([]);
  let cursor = $state<Point | null>(null);
  let dragged: { region: number; vertex: number } | null = null;
  /** The click that ends a drag places no vertex. */
  let suppressClick = false;

  function pointOf(event: MouseEvent): Point {
    const rect = svg?.getBoundingClientRect();
    return rect ? toNormalized(event.clientX, event.clientY, rect) : [0, 0];
  }

  function onclick(event: MouseEvent) {
    if (suppressClick) {
      suppressClick = false;
      return;
    }
    const point = pointOf(event);
    if (!closesPolygon(drawing, point)) {
      drawing = [...drawing, point];
      return;
    }
    onadd(drawing);
    drawing = [];
  }

  function onpointermove(event: PointerEvent) {
    cursor = pointOf(event);
    if (dragged !== null) onmove(dragged.region, dragged.vertex, cursor);
  }

  function grab(region: number, vertex: number, event: PointerEvent) {
    event.stopPropagation();
    dragged = { region, vertex };
    suppressClick = true;
    svg?.setPointerCapture(event.pointerId);
  }

  function onkeydown(region: number, vertex: number, event: KeyboardEvent) {
    const steps: Record<string, Point> = {
      ArrowLeft: [-NUDGE, 0],
      ArrowRight: [NUDGE, 0],
      ArrowUp: [0, -NUDGE],
      ArrowDown: [0, NUDGE],
    };
    const polygon = regions[region]?.polygon;
    const at = polygon?.[vertex];
    if (polygon === undefined || at === undefined) return;
    const step = steps[event.key];
    if (step !== undefined) {
      event.preventDefault();
      onmove(region, vertex, [clamp01(at[0] + step[0]), clamp01(at[1] + step[1])]);
    } else if (event.key === "Delete" && polygon.length > 3) {
      onremove(region, vertex);
    }
  }
</script>

<svelte:window onkeydown={(e) => e.key === "Escape" && (drawing = [])} />

<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions --
     drawing freehand needs a pointer; "Add a rectangle" beside this and the
     vertices below give the keyboard the same shapes. -->
<svg
  bind:this={svg}
  viewBox="0 0 {W} {H}"
  preserveAspectRatio="none"
  role="group"
  aria-label={label}
  {onclick}
  {onpointermove}
  onpointerup={() => (dragged = null)}
>
  {#each others as region, i (i)}
    <polygon
      points={polygonPoints(region.polygon, W, H)}
      fill="none"
      stroke="#97a4b1"
      stroke-width="0.4"
      stroke-dasharray="1.5,1"
    />
  {/each}
  {#each regions as region, i (i)}
    <polygon
      points={polygonPoints(region.polygon, W, H)}
      fill={zoneColor(i)}
      fill-opacity="0.2"
      stroke={zoneColor(i)}
      stroke-width="0.6"
    />
    {#each region.polygon as [x, y], v (v)}
      <circle
        cx={x * W}
        cy={y * H}
        r="1.8"
        fill={zoneColor(i)}
        role="button"
        tabindex="0"
        aria-label={`Vertex ${v + 1} of ${region.name}`}
        onpointerdown={(e) => grab(i, v, e)}
        onkeydown={(e) => onkeydown(i, v, e)}
      />
    {/each}
  {/each}
  {#if drawing.length > 0}
    <polyline
      points={polygonPoints(cursor ? [...drawing, cursor] : drawing, W, H)}
      fill="none"
      stroke="#d7dde3"
      stroke-width="0.4"
      stroke-dasharray="1.5,1"
    />
    {#each drawing as [x, y], i (i)}
      <circle cx={x * W} cy={y * H} r={i === 0 ? 2 : 1.2} fill="#d7dde3" />
    {/each}
  {/if}
</svg>

<style>
  svg {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    cursor: crosshair;
    touch-action: none;
  }
  circle[role="button"] {
    cursor: grab;
  }
  circle:focus-visible {
    outline: none;
    stroke: #fff;
    stroke-width: 0.8;
  }
</style>
