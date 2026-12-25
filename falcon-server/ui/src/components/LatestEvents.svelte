<script lang="ts">
  // What was last seen and heard, and what is as it happens. A camera without
  // detection or sound classification adds nothing, which is not a fault.
  import { onMount } from "svelte";

  import { api, ok } from "../lib/api";
  import { cameraName } from "../lib/cameras";
  import { onEvent, streamStatus } from "../lib/events";
  import { clock, percent, words } from "../lib/format";
  import { link } from "../lib/router";
  import { Task } from "../lib/task.svelte";

  interface Seen {
    id: string;
    camera_id: string;
    occurred_at: string;
    label: string;
    confidence: number;
    plate?: string | null;
    heard: boolean;
  }

  const KEPT = 20;
  let events = $state<Seen[]>([]);
  const loading = new Task();

  function add(rows: Omit<Seen, "heard">[], heard: boolean) {
    const byId = new Map(events.map((event) => [event.id, event]));
    for (const row of rows) byId.set(row.id, { ...row, heard });
    events = [...byId.values()]
      .sort((a, b) => Date.parse(b.occurred_at) - Date.parse(a.occurred_at))
      .slice(0, KEPT);
  }

  async function read() {
    const query = { params: { query: { limit: KEPT } } };
    const [seen, heard] = await Promise.all([
      ok(api.GET("/api/detections", query)),
      ok(api.GET("/api/audio-events", query)),
    ]);
    add(seen, false);
    add(heard, true);
  }

  onMount(() => {
    void loading.run(read);
    const stops = [
      onEvent("detection", (event) => {
        add([event], false);
        // What a plate says is in the stored row only (adr/0080).
        if (event.label === "license_plate") void loading.run(read);
      }),
      onEvent("audio", (event) => add([event], true)),
    ];
    return () => {
      for (const stop of stops) stop();
    };
  });
</script>

<section class="panel">
  <h2>
    Latest events
    {#if $streamStatus === "retrying"}<span class="warn">reconnecting…</span>{/if}
  </h2>
  {#if loading.error !== null}
    <p class="error" role="alert">{loading.error}</p>
  {:else if events.length === 0}
    <p class="dim">{loading.busy ? "Loading…" : "Nothing detected yet."}</p>
  {/if}
  <ul class="plain lines">
    {#each events as event (event.id)}
      <li>
        <a
          href={`/ui/playback/${event.camera_id}?at=${encodeURIComponent(event.occurred_at)}`}
          onclick={link}
        >
          {clock(event.occurred_at)}
        </a>
        <strong>{words(event.label)}</strong>
        {#if event.plate}<code>{event.plate}</code>{/if}
        <span class="dim">{percent(event.confidence)}{event.heard ? ", heard" : ""}</span>
        <span class="dim spread">{$cameraName(event.camera_id)}</span>
      </li>
    {/each}
  </ul>
</section>
