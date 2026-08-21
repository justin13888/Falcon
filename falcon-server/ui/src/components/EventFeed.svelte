<script lang="ts">
  // Live event feed, shared by detections and audio events (ops-ui.md "Live
  // camera grid"): seeded with `{field}(limit: 20)`, then follows the
  // graphql-transport-ws subscription, newest first, capped at 50 rows.
  // Missed events are recoverable because events are DB rows first
  // (api/graphql.md A2). `audioEvents` rows appear only when the audio
  // subsystem is enabled (cv/audio.md); an empty stream is not an error.
  import { onMount } from "svelte";

  import { gql, subscribe, type SubscriptionStatus } from "../lib/graphql";

  interface FeedEvent {
    id: string;
    cameraId: string;
    occurredAt: string;
    label: string;
    confidence: number;
  }

  let {
    field = "detectionEvents",
    title = "Detections",
    emptyNote = "no events yet",
  }: {
    field?: "detectionEvents" | "audioEvents";
    title?: string;
    emptyNote?: string;
  } = $props();

  const EVENT_FIELDS = "id cameraId occurredAt label confidence";
  const MAX_ROWS = 50;

  let events = $state<FeedEvent[]>([]);
  let status = $state<SubscriptionStatus>("connecting");
  let error = $state<string | null>(null);

  onMount(() => {
    void gql<Record<string, FeedEvent[]>>(`{ ${field}(limit: 20) { ${EVENT_FIELDS} } }`)
      .then((data) => {
        events = [...events, ...(data[field] ?? [])].slice(0, MAX_ROWS);
      })
      .catch((e: unknown) => {
        error = e instanceof Error ? e.message : String(e);
      });

    return subscribe<Record<string, FeedEvent>>(
      `subscription { ${field} { ${EVENT_FIELDS} } }`,
      (data) => {
        const evt = data[field];
        if (evt) events = [evt, ...events].slice(0, MAX_ROWS);
      },
      (s) => {
        status = s;
      },
    );
  });

  const statusLabel = $derived(
    status === "live" ? "(live)" : status === "retrying" ? "(disconnected — retrying)" : "(connecting…)",
  );
</script>

<section>
  <h2>{title} <span class="dim">{statusLabel}</span></h2>
  <ul>
    {#if error !== null}
      <li class="error">{error}</li>
    {/if}
    {#if error === null && events.length === 0}
      <li class="dim">{emptyNote}</li>
    {/if}
    {#each events as evt (evt.id)}
      <li>
        <span class="at">{new Date(evt.occurredAt).toLocaleTimeString()}</span>
        <span class="label">{evt.label}</span>
        <span class="conf">{(evt.confidence * 100).toFixed(0)}%</span>
        <span class="dim cam">{evt.cameraId.slice(0, 8)}</span>
      </li>
    {/each}
  </ul>
</section>

<style>
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
    max-width: 48rem;
  }
  li {
    display: flex;
    gap: 0.75rem;
    padding: 0.3rem 0.5rem;
    border-bottom: 1px solid #232b34;
    font-variant-numeric: tabular-nums;
  }
  .label {
    font-weight: 600;
    min-width: 7rem;
  }
  .conf {
    color: var(--dim);
  }
</style>
