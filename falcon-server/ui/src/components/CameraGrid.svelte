<script module lang="ts">
  // GraphQL shape: `{ cameras { id name state stateDetail } }` (ops-ui.md
  // "Live camera grid"; the enum serializes SCREAMING_SNAKE).
  export interface Camera {
    id: string;
    name: string;
    state: string;
    stateDetail: string | null;
  }
</script>

<script lang="ts">
  import { onMount } from "svelte";

  import { gql } from "../lib/graphql";
  import CameraCard from "./CameraCard.svelte";

  let cameras = $state<Camera[] | null>(null);
  let error = $state<string | null>(null);

  onMount(async () => {
    try {
      const data = await gql<{ cameras: Camera[] }>("{ cameras { id name state stateDetail } }");
      cameras = data.cameras;
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    }
  });
</script>

<section>
  <h2>Cameras</h2>
  {#if error !== null}
    <p class="error">{error}</p>
  {:else if cameras === null}
    <p class="dim">loading…</p>
  {:else if cameras.length === 0}
    <p class="dim">no cameras configured</p>
  {:else}
    <div class="grid">
      {#each cameras as camera (camera.id)}
        <CameraCard {camera} />
      {/each}
    </div>
  {/if}
</section>

<style>
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(320px, 1fr));
    gap: 1rem;
  }
</style>
