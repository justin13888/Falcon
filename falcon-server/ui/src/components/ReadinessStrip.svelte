<script lang="ts">
  // Readiness chips: /health/ready every 5 s, one chip per check, failure
  // detail in the tooltip (ops-ui.md "Live camera grid"). Unauthenticated by
  // design (api/http.md A2). The `cv:decode` chip (ops-ui.md V10 discharge)
  // rides the same 5 s cadence but sources from the `systemHealth` GraphQL
  // surface — the readiness probe covers database/storage/disk, while decode
  // health is published to the bus and persisted as system events
  // (cv/pipeline.md, server/wiring.md) — so it polls only once the auth
  // store settles and simply stays absent when no row exists yet.
  import { onMount } from "svelte";

  import { auth } from "../lib/auth";
  import { gql } from "../lib/graphql";

  interface HealthRow {
    component: string;
    status: "UP" | "DEGRADED" | "DOWN";
    detail: string | null;
  }

  let checks = $state<[string, string][]>([]);
  let unreachable = $state<string | null>(null);
  let decode = $state<HealthRow | null>(null);

  async function poll() {
    try {
      const resp = await fetch("/health/ready");
      const body = (await resp.json()) as { checks: Record<string, string> };
      checks = Object.entries(body.checks);
      unreachable = null;
    } catch (e) {
      unreachable = String(e);
    }
    // Newest-first rows (api/graphql.md `systemHealth`); the latest
    // `cv:decode` row is the current decode-backend health (S62).
    if ($auth.phase === "authenticated" || $auth.phase === "disabled") {
      try {
        const data = await gql<{ systemHealth: HealthRow[] }>(
          "{ systemHealth(limit: 100) { component status detail } }",
        );
        decode = data.systemHealth.find((r) => r.component === "cv:decode") ?? null;
      } catch {
        decode = null;
      }
    }
  }

  onMount(() => {
    void poll();
    const timer = setInterval(() => void poll(), 5000);
    return () => clearInterval(timer);
  });

  const decodeClass = $derived(
    decode === null ? "" : decode.status === "UP" ? "ok" : decode.status === "DEGRADED" ? "warn" : "bad",
  );
</script>

<div class="checks" title="/health/ready">
  {#if unreachable !== null}
    <span class="check bad" title={unreachable}>unreachable</span>
  {:else}
    {#each checks as [name, status] (name)}
      <span class="check {status === 'ok' ? 'ok' : 'bad'}" title={status === "ok" ? name : status}>
        {name}
      </span>
    {/each}
    {#if decode !== null}
      <span class="check {decodeClass}" title={decode.detail ?? "cv:decode"}>cv:decode</span>
    {/if}
  {/if}
</div>

<style>
  .checks {
    display: flex;
    gap: 0.5rem;
    flex-wrap: wrap;
  }
  .check {
    padding: 0.1rem 0.55rem;
    border-radius: 1rem;
    background: var(--panel);
    border: 1px solid var(--dim);
  }
  .check.ok {
    border-color: var(--ok);
    color: var(--ok);
  }
  .check.warn {
    border-color: var(--warn);
    color: var(--warn);
  }
  .check.bad {
    border-color: var(--bad);
    color: var(--bad);
  }
</style>
