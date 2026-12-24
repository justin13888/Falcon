<script lang="ts">
  // The zones motion and objects count in, and the masks analysis never looks
  // behind (adr/0038), drawn over the live picture.
  import { untrack } from "svelte";

  import LiveVideo from "../components/LiveVideo.svelte";
  import RegionOverlay from "../components/RegionOverlay.svelte";
  import { api, ok, type Schemas } from "../lib/api";
  import { cameras, refreshCameras } from "../lib/cameras";
  import { list } from "../lib/format";
  import { link } from "../lib/router";
  import { Task } from "../lib/task.svelte";
  import {
    type EditableMask,
    type EditableZone,
    freeName,
    type Point,
    points,
    validateZones,
  } from "../lib/zones";

  let { cameraId }: { cameraId: string } = $props();

  const camera = $derived($cameras?.find((c) => c.id === cameraId));
  let kind = $state<"zones" | "masks">("zones");
  let zones = $state<EditableZone[]>([]);
  let masks = $state<EditableMask[]>([]);
  let dirty = $state(false);
  let saved = $state(false);
  let filled = $state(false);
  const saving = new Task();

  const regions = $derived(kind === "zones" ? zones : masks);
  const noun = $derived(kind === "zones" ? "zone" : "mask");

  function fill(c: Schemas["Camera"]) {
    zones = c.zones.map((zone) => ({ ...zone, polygon: points(zone.polygon) }));
    masks = c.masks.map((mask) => ({ ...mask, polygon: points(mask.polygon) }));
    dirty = false;
    filled = true;
  }

  // Once: a state change must not undo what is being drawn.
  $effect(() => {
    if (camera !== undefined && !untrack(() => filled)) fill(camera);
  });

  function changed() {
    dirty = true;
    saved = false;
  }

  function add(polygon: Point[]) {
    const region = { name: freeName(regions, noun), polygon };
    if (kind === "zones") zones.push(region);
    else masks.push(region);
    changed();
  }

  const RECTANGLE: Point[] = [
    [0.3, 0.3],
    [0.7, 0.3],
    [0.7, 0.7],
    [0.3, 0.7],
  ];

  async function save() {
    saved = await saving.run(async () => {
      const refused = validateZones(zones) ?? validateZones(masks, "mask");
      if (refused !== null) throw new Error(refused);
      const params = { params: { path: { camera_id: cameraId } } };
      await ok(api.PUT("/api/cameras/{camera_id}/zones", { ...params, body: { zones } }));
      fill(await ok(api.PUT("/api/cameras/{camera_id}/masks", { ...params, body: { masks } })));
      await refreshCameras();
    });
  }

  /** The number typed, or null for none. */
  const number = (event: Event) => {
    const { valueAsNumber } = event.currentTarget as HTMLInputElement;
    return Number.isNaN(valueAsNumber) ? null : valueAsNumber;
  };
</script>

<div class="page">
  <h1>Zones and masks of {camera?.name ?? "a camera"}</h1>
  <p><a href={`/ui/cameras/${cameraId}`} onclick={link}>Back to the camera</a></p>
  {#if camera === undefined}
    <p class="dim">{$cameras === null ? "Loading…" : "There is no such camera."}</p>
  {:else}
    <div class="row" role="group" aria-label="What to edit">
      <button aria-pressed={kind === "zones"} onclick={() => (kind = "zones")}>Zones</button>
      <button aria-pressed={kind === "masks"} onclick={() => (kind = "masks")}>Masks</button>
      <button onclick={() => add(RECTANGLE.map(([x, y]) => [x, y]))}>Add a rectangle</button>
    </div>
    <p class="dim">
      {kind === "zones"
        ? "With no zone, motion and objects count anywhere. An object in a zone that counts it makes an alert."
        : "Nothing behind a mask is analysed. It is still recorded."}
      Click the picture to draw; click the first point again to close the shape.
    </p>
    <div class="frame">
      <LiveVideo {cameraId} name={camera.name} />
      {#key kind}
        <RegionOverlay
          {regions}
          others={kind === "zones" ? masks : zones}
          label={`${camera.name}: ${kind}`}
          onadd={add}
          onmove={(region, vertex, to) => {
            regions[region]?.polygon.splice(vertex, 1, to);
            changed();
          }}
          onremove={(region, vertex) => {
            regions[region]?.polygon.splice(vertex, 1);
            changed();
          }}
        />
      {/key}
    </div>
    <ul class="plain stack" oninput={changed}>
      {#each regions as region, i (region)}
        <li>
          <fieldset class="fields">
            <legend>{region.name || `Unnamed ${noun}`}</legend>
            <label class="field">Name <input bind:value={region.name} required /></label>
            {#if kind === "zones"}
              {@const zone = region as EditableZone}
              <label class="field">
                Only these objects
                <input
                  placeholder="any; or person, car"
                  value={zone.objects?.join(", ") ?? ""}
                  onchange={(e) => (zone.objects = list(e.currentTarget.value))}
                />
              </label>
              <label class="field">
                Seconds before one counts
                <input
                  type="number"
                  min="0"
                  max="86400"
                  step="any"
                  placeholder="0"
                  value={zone.loitering_seconds}
                  oninput={(e) => (zone.loitering_seconds = number(e))}
                />
              </label>
              <label class="field">
                Smallest object (part of the picture)
                <input
                  type="number"
                  min="0"
                  max="0.99"
                  step="any"
                  placeholder="0"
                  value={zone.min_area}
                  oninput={(e) => (zone.min_area = number(e))}
                />
              </label>
              <label class="field">
                Motion sensitivity
                <input
                  type="number"
                  min="0"
                  max="1"
                  step="any"
                  placeholder="the camera's"
                  value={zone.sensitivity}
                  oninput={(e) => (zone.sensitivity = number(e))}
                />
              </label>
            {/if}
            <div class="row">
              <button
                class="danger"
                aria-label={`Delete ${region.name}`}
                onclick={() => {
                  if (kind === "zones") zones.splice(i, 1);
                  else masks.splice(i, 1);
                  changed();
                }}
              >
                Delete
              </button>
            </div>
          </fieldset>
        </li>
      {:else}
        <li class="dim">No {kind}.</li>
      {/each}
    </ul>
    <div class="row">
      <button class="primary" disabled={!dirty || saving.busy} onclick={() => void save()}>
        Save zones and masks
      </button>
      <button
        disabled={!dirty || saving.busy}
        onclick={() => {
          fill(camera);
          saving.error = null;
        }}
      >
        Undo changes
      </button>
      {#if saved && !dirty}<span class="ok" role="status">Saved.</span>{/if}
    </div>
    {#if saving.error !== null}<p class="error" role="alert">{saving.error}</p>{/if}
  {/if}
</div>

<style>
  .frame {
    position: relative;
    max-width: 64rem;
  }
</style>
