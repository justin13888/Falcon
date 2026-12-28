<script lang="ts">
  // A picture the API serves, fetched only once it is on screen.
  import { whileVisible } from "../lib/visible";

  let { path, alt }: { path: string; alt: string } = $props();

  let shown = $state(false);
  let failed = $state(false);

  function load() {
    shown = true;
  }
</script>

<div class="picture" {@attach whileVisible(load)}>
  {#if failed}
    <span class="dim">No picture</span>
  {:else if shown}
    <img src={path} {alt} onerror={() => (failed = true)} />
  {/if}
</div>

<style>
  .picture {
    display: grid;
    place-items: center;
    aspect-ratio: 16/9;
    background: #000;
    overflow: hidden;
  }
  img {
    width: 100%;
    height: 100%;
    object-fit: contain;
  }
</style>
