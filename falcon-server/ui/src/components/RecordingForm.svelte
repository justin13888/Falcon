<script lang="ts">
  // What of a camera's footage is kept, when, and for how long (adr/0066).
  import { onMount } from "svelte";

  import { api, ok, type Schemas } from "../lib/api";
  import { offsetLabel, utcOffsetMinutes, WEEKDAYS } from "../lib/format";
  import { Task } from "../lib/task.svelte";

  let { cameraId }: { cameraId: string } = $props();

  const GIB = 1024 ** 3;
  const MODES: { value: Schemas["RecordingMode"]; label: string }[] = [
    { value: "continuous", label: "Everything" },
    { value: "motion", label: "Motion" },
    { value: "events", label: "Events" },
  ];

  let recording = $state<Schemas["CameraRecording"] | null>(null);
  let quotaGib = $state(0);
  let saved = $state(false);
  const task = new Task();
  const path = $derived({ camera_id: cameraId });

  function show(next: Schemas["CameraRecording"]) {
    recording = next;
    quotaGib = next.settings.quota_bytes / GIB;
  }

  onMount(() => {
    void task.run(async () =>
      show(await ok(api.GET("/api/cameras/{camera_id}/recording", { params: { path } }))),
    );
  });

  async function save(event: SubmitEvent) {
    event.preventDefault();
    const settings = recording?.settings;
    if (!settings) return;
    saved = await task.run(async () => {
      const body = { ...settings, quota_bytes: Math.round(quotaGib * GIB) };
      show(await ok(api.PUT("/api/cameras/{camera_id}/recording", { params: { path }, body })));
    });
  }

  async function reset() {
    saved = await task.run(async () =>
      show(await ok(api.DELETE("/api/cameras/{camera_id}/recording", { params: { path } }))),
    );
  }

  function addWindow() {
    if (recording === null) return;
    const { schedule } = recording.settings;
    if (schedule.windows.length === 0) schedule.utc_offset = offsetLabel(utcOffsetMinutes());
    schedule.windows.push({ days: [...WEEKDAYS], start: "22:00", end: "24:00", mode: "motion" });
  }
</script>

<form class="panel stack" onsubmit={save} oninput={() => (saved = false)}>
  <h2>Recording</h2>
  {#if recording !== null}
    {@const settings = recording.settings}
    <div class="fields">
      <label class="field">
        Keep
        <select bind:value={settings.mode}>
          {#each MODES as { value, label } (value)}<option {value}>{label}</option>{/each}
        </select>
      </label>
      <label class="field">
        Days kept (0: forever)
        <input type="number" min="0" step="1" required bind:value={settings.continuous_days} />
      </label>
      <label class="field">
        Days events are kept (0: forever)
        <input type="number" min="0" step="1" required bind:value={settings.event_days} />
      </label>
      <label class="field">
        Most footage (GiB, 0: no limit)
        <input type="number" min="0" step="any" required bind:value={quotaGib} />
      </label>
      <label class="field">
        Seconds kept before
        <input type="number" min="0" step="1" required bind:value={settings.pre_roll_seconds} />
      </label>
      <label class="field">
        Seconds kept after
        <input type="number" min="0" step="1" required bind:value={settings.post_roll_seconds} />
      </label>
    </div>
    <fieldset class="stack">
      <legend>Schedule</legend>
      {#if settings.schedule.windows.length === 0}
        <p class="dim">The same at all times.</p>
      {:else}
        <label class="field">
          Offset from UTC
          <input pattern="[+\-]\d\d:\d\d" required bind:value={settings.schedule.utc_offset} />
        </label>
      {/if}
      {#each settings.schedule.windows as slot, index (slot)}
        <fieldset class="row">
          <legend>Window {index + 1}</legend>
          {#each WEEKDAYS as day (day)}
            <label class="check">
              <input type="checkbox" value={day} bind:group={slot.days} />
              {day.slice(0, 3)}
            </label>
          {/each}
          <label class="check">
            from <input size="5" pattern="\d\d:\d\d" required bind:value={slot.start} />
          </label>
          <label class="check">
            to <input size="5" pattern="\d\d:\d\d" required bind:value={slot.end} />
          </label>
          <label class="check">
            keep
            <select bind:value={slot.mode}>
              {#each MODES as { value, label } (value)}<option {value}>{label}</option>{/each}
            </select>
          </label>
          <button
            type="button"
            class="danger"
            aria-label={`Delete window ${index + 1}`}
            onclick={() => settings.schedule.windows.splice(index, 1)}
          >
            Delete
          </button>
        </fieldset>
      {/each}
      <div><button type="button" onclick={addWindow}>Add a window</button></div>
    </fieldset>
    <div class="row">
      <button class="primary" disabled={task.busy}>Save recording</button>
      {#if recording.stored}
        <button type="button" disabled={task.busy} onclick={() => void reset()}>
          Back to the default
        </button>
      {/if}
      {#if saved}<span class="ok" role="status">Saved.</span>{/if}
    </div>
  {/if}
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
</form>
