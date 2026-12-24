<script lang="ts">
  // A picture the API serves, fetched only once it is on screen.
  import { type ImageSource, imageSource } from "../lib/images";
  import { whileVisible } from "../lib/visible";

  let { path, alt }: { path: string; alt: string } = $props();

  let source = $state.raw<ImageSource | null>(null);
  let failed = $state(false);

  function load() {
    if (source !== null) return;
    imageSource(path).then(
      (loaded) => (source = loaded),
      () => (failed = true),
    );
  }
  $effect(() => () => source?.release());
</script>

<div class="picture" {@attach whileVisible(load)}>
  {#if failed}
    <span class="dim">No picture</span>
  {:else if source !== null}
    <img src={source.url} {alt} onerror={() => (failed = true)} />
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
