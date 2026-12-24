<script lang="ts">
  // Which cameras, and which groups when the caller binds them.
  import { cameraGroups, cameras } from "../lib/cameras";

  let {
    legend,
    cameraIds = $bindable(),
    groupIds = $bindable(),
  }: { legend: string; cameraIds: string[]; groupIds?: string[] } = $props();
</script>

<fieldset>
  <legend>{legend}</legend>
  <div class="choices">
    {#if groupIds !== undefined}
      {#each $cameraGroups as group (group.id)}
        <label class="check">
          <input type="checkbox" value={group.id} bind:group={groupIds} />
          <span>{group.name} <span class="dim">(group)</span></span>
        </label>
      {/each}
    {/if}
    {#each $cameras ?? [] as camera (camera.id)}
      <label class="check">
        <input type="checkbox" value={camera.id} bind:group={cameraIds} />
        {camera.name}
      </label>
    {:else}
      <span class="dim">No cameras.</span>
    {/each}
  </div>
</fieldset>

<style>
  .choices {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem 1.2rem;
    max-height: 14rem;
    overflow-y: auto;
  }
</style>
