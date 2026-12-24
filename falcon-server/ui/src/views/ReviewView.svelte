<script lang="ts">
  // The review queue: what happened that the caller has not looked at yet,
  // new items joining it as they start.
  import { onMount } from "svelte";

  import ReviewGrid from "../components/ReviewGrid.svelte";
  import { api, ok, type Schemas } from "../lib/api";
  import { cameras } from "../lib/cameras";
  import { onEvent } from "../lib/events";
  import { utcOffsetMinutes } from "../lib/format";
  import { type ReviewFilter, ReviewList } from "../lib/review.svelte";
  import { Task } from "../lib/task.svelte";

  const DAY_MS = 86_400_000;

  let severity = $state<"" | Schemas["ReviewSeverity"]>("alert");
  let cameraId = $state("");
  let showReviewed = $state(false);
  let day = $state<string | null>(null);
  let days = $state<Schemas["ReviewDay"][]>([]);
  const queue = new ReviewList();
  const marking = new Task();

  const filter = $derived.by((): ReviewFilter => {
    // The day as this browser's clock has it, as the summary counts it.
    const start = day === null ? null : new Date(`${day}T00:00`).getTime();
    return {
      false_positive: false,
      ...(severity === "" ? {} : { severity }),
      ...(cameraId === "" ? {} : { camera_id: [cameraId] }),
      ...(showReviewed ? {} : { reviewed: false }),
      ...(start === null
        ? {}
        : {
            since: new Date(start).toISOString(),
            until: new Date(start + DAY_MS).toISOString(),
          }),
    };
  });

  $effect(() => {
    void queue.search(filter);
  });

  async function summarize() {
    try {
      const query = {
        since: new Date(Date.now() - 7 * DAY_MS).toISOString(),
        reviewed: false,
        false_positive: false,
        utc_offset_minutes: utcOffsetMinutes(),
      };
      days = await ok(api.GET("/api/review/summary", { params: { query } }));
    } catch {
      // The days are a shortcut; the queue says what is wrong.
      days = [];
    }
  }

  async function reviewAll() {
    const waiting = queue.entries.filter((entry) => !entry.reviewed_at);
    await marking.run(async () => {
      for (const { item } of waiting) {
        const path = { review_item_id: item.id };
        queue.replace(
          await ok(api.PUT("/api/review/{review_item_id}/reviewed", { params: { path } })),
        );
      }
    });
    await Promise.all([queue.search(filter), summarize()]);
  }

  onMount(() => {
    void summarize();
    return onEvent("review_item", (item) =>
      queue.take(
        item,
        (severity === "" || item.severity === severity) &&
          (cameraId === "" || item.camera_id === cameraId) &&
          day === null &&
          !item.ended_at,
      ),
    );
  });
</script>

<div class="page">
  <h1>Review</h1>
  <div class="row">
    <div class="row" role="group" aria-label="Severity">
      <button aria-pressed={severity === "alert"} onclick={() => (severity = "alert")}>
        Alerts
      </button>
      <button aria-pressed={severity === "detection"} onclick={() => (severity = "detection")}>
        Detections
      </button>
      <button aria-pressed={severity === ""} onclick={() => (severity = "")}>Both</button>
    </div>
    <label class="check">
      Camera
      <select bind:value={cameraId}>
        <option value="">All</option>
        {#each $cameras ?? [] as camera (camera.id)}
          <option value={camera.id}>{camera.name}</option>
        {/each}
      </select>
    </label>
    <label class="check">
      <input type="checkbox" bind:checked={showReviewed} /> Show reviewed
    </label>
    <button
      class="spread"
      disabled={marking.busy || !queue.entries.some((entry) => !entry.reviewed_at)}
      onclick={() => void reviewAll()}
    >
      Mark all shown reviewed
    </button>
  </div>
  {#if days.length > 0}
    <div class="row" role="group" aria-label="Day">
      {#each days as { day: date, alerts, detections } (date)}
        <button aria-pressed={day === date} onclick={() => (day = day === date ? null : date)}>
          {date}: {severity === "alert"
            ? alerts
            : severity === "detection"
              ? detections
              : alerts + detections}
        </button>
      {/each}
    </div>
  {/if}
  {#if marking.error !== null}<p class="error" role="alert">{marking.error}</p>{/if}
  <ReviewGrid list={queue} empty="Nothing left to review." />
</div>
