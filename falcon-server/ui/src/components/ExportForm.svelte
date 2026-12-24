<script lang="ts">
  // A part of the timeline as an MP4: selected by dragging along the bar or by
  // marking its ends at the playhead, then queued as an export job.
  import { api, ok, type Schemas } from "../lib/api";
  import { clock, duration } from "../lib/format";
  import { navigate } from "../lib/router";
  import { Task } from "../lib/task.svelte";
  import { isValidVodRange } from "../lib/timeline";

  let {
    cameraId,
    fromMs,
    toMs,
    playheadMs,
    selection = $bindable(),
  }: {
    cameraId: string;
    fromMs: number;
    toMs: number;
    playheadMs: number | null;
    selection: { fromMs: number; toMs: number } | null;
  } = $props();

  let speed = $state(1);
  const task = new Task();
  const at = $derived(playheadMs ?? fromMs);

  async function start() {
    const range = selection;
    if (range === null) return;
    await task.run(async () => {
      const body: Schemas["CreateExport"] = {
        from: new Date(range.fromMs).toISOString(),
        to: new Date(range.toMs).toISOString(),
        ...(speed > 1 ? { timelapse: { speed } } : {}),
      };
      const path = { camera_id: cameraId };
      await ok(api.POST("/api/cameras/{camera_id}/exports", { params: { path }, body }));
      navigate("/ui/exports");
    });
  }
</script>

<section class="panel stack">
  <h2>Export</h2>
  <p class="dim">
    Drag along the bar to select a part, or move the playhead and mark where the part starts and
    ends.
  </p>
  <div class="row">
    <button
      onclick={() => (selection = { fromMs: at, toMs: Math.max(selection?.toMs ?? toMs, at) })}
    >
      Start here
    </button>
    <button
      onclick={() => (selection = { fromMs: Math.min(selection?.fromMs ?? fromMs, at), toMs: at })}
    >
      End here
    </button>
    {#if selection !== null}
      <span role="status">
        {clock(selection.fromMs)} to {clock(selection.toMs)},
        {duration((selection.toMs - selection.fromMs) / 1000)}
      </span>
      <button onclick={() => (selection = null)}>Clear</button>
    {/if}
  </div>
  <div class="row">
    <label class="check">
      Speed
      <select bind:value={speed}>
        <option value={1}>As recorded</option>
        {#each [10, 60, 300, 1800] as times (times)}
          <option value={times}>{times}× timelapse</option>
        {/each}
      </select>
    </label>
    <button
      class="primary"
      disabled={task.busy ||
        selection === null ||
        !isValidVodRange(selection.fromMs, selection.toMs)}
      onclick={() => void start()}
    >
      Export MP4
    </button>
  </div>
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
</section>
