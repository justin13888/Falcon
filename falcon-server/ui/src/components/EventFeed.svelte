<script lang="ts">
  // Detection feed: seeded with `detectionEvents(limit: 20)`, then follows
  // the graphql-transport-ws subscription, newest first, capped at 50 rows
  // (ops-ui.md "Live camera grid"; missed events are recoverable because
  // events are DB rows first, api/graphql.md A2).
  import { onMount } from "svelte";

  import { gql, subscribe, type SubscriptionStatus } from "../lib/graphql";

  interface DetectionEvent {
    id: string;
    cameraId: string;
    occurredAt: string;
    label: string;
    confidence: number;
  }

  const EVENT_FIELDS = "id cameraId occurredAt label confidence";
  const MAX_ROWS = 50;

  let events = $state<DetectionEvent[]>([]);
  let status = $state<SubscriptionStatus>("connecting");
  let error = $state<string | null>(null);

  onMount(() => {
    void gql<{ detectionEvents: DetectionEvent[] }>(
      `{ detectionEvents(limit: 20) { ${EVENT_FIELDS} } }`,
    )
      .then((data) => {
        events = [...events, ...data.detectionEvents].slice(0, MAX_ROWS);
      })
      .catch((e: unknown) => {
        error = e instanceof Error ? e.message : String(e);
      });

    return subscribe<{ detectionEvents: DetectionEvent }>(
      `subscription { detectionEvents { ${EVENT_FIELDS} } }`,
      (data) => {
        events = [data.detectionEvents, ...events].slice(0, MAX_ROWS);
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
  <h2>Detections <span class="dim">{statusLabel}</span></h2>
  <ul>
    {#if error !== null}
      <li class="error">{error}</li>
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
