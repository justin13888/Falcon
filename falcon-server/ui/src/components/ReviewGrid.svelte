<script lang="ts">
  import type { ReviewList } from "../lib/review.svelte";
  import ReviewCard from "./ReviewCard.svelte";

  let { list, empty }: { list: ReviewList; empty: string } = $props();
</script>

{#if list.task.error !== null}
  <p class="error" role="alert">{list.task.error}</p>
{:else if list.entries.length === 0}
  <p class="dim" role="status">{list.read ? empty : "Loading…"}</p>
{/if}
<ul class="plain cards">
  {#each list.entries as entry (entry.item.id)}
    <ReviewCard {entry} onchange={(next) => list.replace(next)} />
  {/each}
</ul>
{#if list.cursor !== null}
  <div>
    <button disabled={list.task.busy} onclick={() => void list.more()}>Show more</button>
  </div>
{/if}
