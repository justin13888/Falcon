<script lang="ts">
  // Readiness chips: /health/ready every 5 s, one chip per check, failure
  // detail in the tooltip (ops-ui.md "Live camera grid"). Unauthenticated by
  // design (api/http.md A2).
  import { onMount } from "svelte";

  let checks = $state<[string, string][]>([]);
  let unreachable = $state<string | null>(null);

  async function poll() {
    try {
      const resp = await fetch("/health/ready");
      const body = (await resp.json()) as { checks: Record<string, string> };
      checks = Object.entries(body.checks);
      unreachable = null;
    } catch (e) {
      unreachable = String(e);
    }
  }

  onMount(() => {
    void poll();
    const timer = setInterval(() => void poll(), 5000);
    return () => clearInterval(timer);
  });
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
  .check.bad {
    border-color: var(--bad);
    color: var(--bad);
  }
</style>
