<script lang="ts">
  // Motion zone editor (ops-ui.md "Motion zone editing", S77 UI): a
  // hand-rolled SVG polygon editor overlaid on the camera's live frame. The
  // wrapped child is the player; the overlay draws the effective zones in
  // normalized [0, 1] coordinates (origin top-left — the config file's own
  // representation) and, in edit mode, lets the operator add vertices by
  // clicking, close a polygon near its first vertex, and drag vertices of
  // existing zones. Writes go through `setCameraZones` (replace, not
  // merge); `clearCameraZones` returns the camera to config-managed zones;
  // `zonesSource` is shown so config-managed zones are never overwritten
  // silently (api/graphql.md "Zone administration").
  import type { Snippet } from "svelte";

  import { describeError, gql } from "../lib/graphql";
  import {
    closesPolygon,
    polygonPoints,
    toNormalized,
    validateZones,
    zoneColor,
    type EditableZone,
  } from "../lib/zones";

  let {
    cameraId,
    zones: initialZones,
    zonesSource,
    onChanged,
    children,
  }: {
    cameraId: string;
    zones: EditableZone[];
    zonesSource: "CONFIG" | "MUTATION";
    onChanged: () => void;
    children: Snippet;
  } = $props();

  // viewBox: 16:9 like the player; only used for rendering — state stays
  // normalized so what is submitted is exactly what the config file holds.
  const W = 160;
  const H = 90;

  // Seeded (and re-seeded on parent reloads) by the $effect below.
  let zones = $state<EditableZone[]>([]);
  let editing = $state(false);
  let drawing = $state<[number, number][]>([]);
  let cursor = $state<[number, number] | null>(null);
  let dragTarget: { zone: number; vertex: number } | null = null;
  let error = $state<string | null>(null);
  let saving = $state(false);
  let dirty = $state(false);

  // Re-seed local state whenever the parent reloads the camera.
  $effect(() => {
    zones = initialZones.map((z) => ({
      name: z.name,
      polygon: z.polygon.map(([x, y]) => [x, y] as [number, number]),
      sensitivity: z.sensitivity,
    }));
    dirty = false;
    drawing = [];
  });

  let svg: SVGSVGElement | undefined = $state();

  function pointFromEvent(e: PointerEvent | MouseEvent): [number, number] {
    const rect = svg?.getBoundingClientRect();
    if (!rect) return [0, 0];
    return toNormalized(e.clientX, e.clientY, rect);
  }

  function onOverlayClick(e: MouseEvent) {
    if (!editing || dragTarget !== null) return;
    const p = pointFromEvent(e);
    if (closesPolygon(drawing, p)) {
      closeDrawing();
      return;
    }
    drawing = [...drawing, p];
  }

  function closeDrawing() {
    if (drawing.length < 3) return;
    const used = new Set(zones.map((z) => z.name));
    let n = zones.length + 1;
    while (used.has(`zone-${n}`)) n++;
    zones = [...zones, { name: `zone-${n}`, polygon: drawing, sensitivity: null }];
    drawing = [];
    dirty = true;
  }

  function cancelDrawing() {
    drawing = [];
  }

  function onKeyDown(e: KeyboardEvent) {
    if (e.key === "Escape") cancelDrawing();
  }

  function onVertexDown(zoneIdx: number, vertexIdx: number, e: PointerEvent) {
    if (!editing) return;
    e.stopPropagation();
    dragTarget = { zone: zoneIdx, vertex: vertexIdx };
    svg?.setPointerCapture(e.pointerId);
  }

  function onOverlayMove(e: PointerEvent) {
    if (!editing) return;
    cursor = pointFromEvent(e);
    if (dragTarget === null) return;
    const zone = zones[dragTarget.zone];
    if (!zone) return;
    zone.polygon[dragTarget.vertex] = pointFromEvent(e);
    zones = [...zones];
    dirty = true;
  }

  function onOverlayUp() {
    // Delay the clear so the click handler sees the drag (capture order).
    if (dragTarget !== null) setTimeout(() => (dragTarget = null), 0);
  }

  function removeZone(idx: number) {
    zones = zones.filter((_, i) => i !== idx);
    dirty = true;
  }

  async function save() {
    error = null;
    const invalid = validateZones(zones);
    if (invalid !== null) {
      error = invalid;
      return;
    }
    saving = true;
    try {
      await gql<{ setCameraZones: { id: string } }>(
        `mutation ($input: SetCameraZonesInput!) { setCameraZones(input: $input) { id } }`,
        {
          input: {
            cameraId,
            zones: zones.map((z) => ({
              name: z.name,
              polygon: z.polygon,
              ...(z.sensitivity === null ? {} : { sensitivity: z.sensitivity }),
            })),
          },
        },
      );
      dirty = false;
      editing = false;
      onChanged();
    } catch (e) {
      // Server-side validation is the authority: the pinned messages —
      // including the empty-mask rasterization error the client cannot
      // check — surface inline here.
      error = describeError(e);
    } finally {
      saving = false;
    }
  }

  async function clearOverride() {
    error = null;
    saving = true;
    try {
      await gql<{ clearCameraZones: { id: string } }>(
        `mutation ($id: ID!) { clearCameraZones(cameraId: $id) { id } }`,
        { id: cameraId },
      );
      dirty = false;
      editing = false;
      onChanged();
    } catch (e) {
      error = describeError(e);
    } finally {
      saving = false;
    }
  }
</script>

<svelte:window onkeydown={onKeyDown} />

<div class="editor">
  <div class="frame">
    {@render children()}
    <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions --
         freehand polygon drawing is inherently pointer-driven; Escape (window
         handler above) cancels, and the zone list below the frame offers
         keyboard-editable name/sensitivity/delete controls for every zone. -->
    <svg
      bind:this={svg}
      class={editing ? "overlay editing" : "overlay"}
      viewBox="0 0 {W} {H}"
      preserveAspectRatio="none"
      role="application"
      aria-label="motion zone editor"
      onclick={onOverlayClick}
      onpointermove={onOverlayMove}
      onpointerup={onOverlayUp}
    >
      {#each zones as zone, zi (zi)}
        <polygon
          points={polygonPoints(zone.polygon, W, H)}
          fill={zoneColor(zi)}
          fill-opacity="0.2"
          stroke={zoneColor(zi)}
          stroke-width="0.6"
        />
        {#if editing}
          {#each zone.polygon as [vx, vy], vi (vi)}
            <circle
              cx={vx * W}
              cy={vy * H}
              r="1.4"
              fill={zoneColor(zi)}
              class="vertex"
              role="button"
              aria-label={`zone ${zone.name} vertex ${vi + 1}`}
              tabindex="-1"
              onpointerdown={(e) => onVertexDown(zi, vi, e)}
            />
          {/each}
        {/if}
      {/each}
      {#if drawing.length > 0}
        <polyline
          points={polygonPoints(cursor ? [...drawing, cursor] : drawing, W, H)}
          fill="none"
          stroke="#d7dde3"
          stroke-width="0.4"
          stroke-dasharray="1.5,1"
        />
        {#each drawing as [dx, dy], di (di)}
          <circle cx={dx * W} cy={dy * H} r={di === 0 ? 1.8 : 1.1} fill="#d7dde3" />
        {/each}
      {/if}
    </svg>
  </div>

  <div class="controls">
    <span class="source dim" title="where the effective zones come from (api/graphql.md)">
      zones: {zonesSource === "MUTATION" ? "override (set via UI/API)" : "config-managed"}
    </span>
    {#if !editing}
      <button onclick={() => (editing = true)}>edit zones</button>
    {:else}
      <button onclick={save} disabled={saving || (!dirty && drawing.length === 0)}>save</button>
      {#if zonesSource === "MUTATION"}
        <button onclick={() => void clearOverride()} disabled={saving} title="delete the override; zones return to config-managed">
          return to config
        </button>
      {/if}
      <button
        onclick={() => {
          editing = false;
          drawing = [];
          onChanged();
        }}
        disabled={saving}
      >
        cancel
      </button>
      {#if drawing.length > 0}
        <span class="dim">click near the first vertex to close ({drawing.length} vertices) — Esc cancels</span>
      {:else}
        <span class="dim">click the frame to start a polygon; drag vertices to adjust</span>
      {/if}
    {/if}
  </div>

  {#if editing && zonesSource === "CONFIG" && zones.length > 0 && dirty}
    <p class="warn-note">
      these zones are config-managed — saving stores a mutation override that takes precedence
      over the config file (undo later with "return to config")
    </p>
  {/if}

  {#if editing}
    <ul class="zone-list">
      {#each zones as zone, zi (zi)}
        <li>
          <span class="swatch" title="zone color">
            <svg viewBox="0 0 10 10" aria-hidden="true"><rect width="10" height="10" fill={zoneColor(zi)} /></svg>
          </span>
          <input
            class="name"
            type="text"
            bind:value={zone.name}
            oninput={() => (dirty = true)}
            aria-label="zone name"
          />
          <label class="dim">
            sensitivity
            <input
              class="sens"
              type="number"
              min="0.05"
              max="1"
              step="0.05"
              placeholder="inherit"
              value={zone.sensitivity ?? ""}
              oninput={(e) => {
                const v = (e.currentTarget as HTMLInputElement).value;
                zone.sensitivity = v === "" ? null : Number(v);
                dirty = true;
              }}
              aria-label="zone sensitivity"
            />
          </label>
          <span class="dim">{zone.polygon.length} vertices</span>
          <button onclick={() => removeZone(zi)}>delete</button>
        </li>
      {/each}
      {#if zones.length === 0}
        <li class="dim">
          no zones — an empty saved list is a legal override meaning "no zones" (the whole frame)
        </li>
      {/if}
    </ul>
  {/if}

  {#if error !== null}
    <p class="error">{error}</p>
  {/if}
</div>

<style>
  .frame {
    position: relative;
    max-width: 64rem;
  }
  .overlay {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    pointer-events: none;
  }
  .overlay.editing {
    pointer-events: auto;
    cursor: crosshair;
    touch-action: none;
  }
  .vertex {
    cursor: grab;
  }
  .controls {
    display: flex;
    gap: 0.6rem;
    align-items: center;
    flex-wrap: wrap;
    margin-top: 0.5rem;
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
  .warn-note {
    color: var(--warn);
    margin: 0.4rem 0 0;
    max-width: 48rem;
  }
  .zone-list {
    list-style: none;
    margin: 0.5rem 0 0;
    padding: 0;
    display: grid;
    gap: 0.3rem;
    max-width: 48rem;
  }
  .zone-list li {
    display: flex;
    gap: 0.6rem;
    align-items: center;
    flex-wrap: wrap;
  }
  .swatch svg {
    width: 0.8rem;
    height: 0.8rem;
    display: block;
    border-radius: 2px;
  }
  input {
    background: var(--panel);
    color: var(--text);
    border: 1px solid var(--dim);
    border-radius: 4px;
    padding: 0.15rem 0.4rem;
    font: inherit;
  }
  .name {
    width: 9rem;
  }
  .sens {
    width: 5.5rem;
  }
  .zone-list label {
    display: flex;
    gap: 0.3rem;
    align-items: center;
  }
  .error {
    margin: 0.4rem 0 0;
  }
</style>
