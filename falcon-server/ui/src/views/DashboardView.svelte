<script lang="ts">
  // The live grid. Every camera plays its substream; choosing one plays its
  // main stream across the grid, and Escape or choosing it again puts it back.
  import CameraCard from "../components/CameraCard.svelte";
  import LatestEvents from "../components/LatestEvents.svelte";
  import { cameraGroups, cameras, camerasError } from "../lib/cameras";
  import { isAdmin } from "../lib/me";
  import { link } from "../lib/router";

  let groupId = $state("");
  let chosenId = $state<string | null>(null);

  const shown = $derived.by(() => {
    const group = $cameraGroups.find((g) => g.id === groupId);
    const members = group && new Set(group.camera_ids);
    return $cameras?.filter((camera) => !members || members.has(camera.id)) ?? [];
  });
</script>

<svelte:window onkeydown={(e) => e.key === "Escape" && (chosenId = null)} />

<div class="page">
  <div class="row">
    <h1>Live</h1>
    {#if $cameraGroups.length > 0}
      <label class="check spread">
        Group
        <select bind:value={groupId}>
          <option value="">All cameras</option>
          {#each $cameraGroups as group (group.id)}
            <option value={group.id}>{group.name}</option>
          {/each}
        </select>
      </label>
    {/if}
  </div>
  {#if $camerasError !== null}
    <p class="error" role="alert">{$camerasError}</p>
  {/if}
  {#if $cameras === null}
    {#if $camerasError === null}<p class="dim">Loading cameras…</p>{/if}
  {:else if shown.length === 0}
    <p class="dim">
      No cameras to show.
      {#if $isAdmin}<a href="/ui/cameras/new" onclick={link}>Add a camera</a>{/if}
    </p>
  {:else}
    <ul class="plain cards">
      {#each shown as camera (camera.id)}
        <CameraCard
          {camera}
          chosen={camera.id === chosenId}
          onchoose={() => (chosenId = camera.id === chosenId ? null : camera.id)}
        />
      {/each}
    </ul>
  {/if}
  <LatestEvents />
</div>
