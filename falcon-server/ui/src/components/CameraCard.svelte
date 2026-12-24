<script lang="ts">
  // One camera of the live grid: its substream, or once chosen its main
  // stream across the whole grid. A camera that is not healthy says why.
  import type { Camera } from "../lib/cameras";
  import { link } from "../lib/router";
  import CameraState from "./CameraState.svelte";
  import LiveVideo from "./LiveVideo.svelte";

  let { camera, chosen, onchoose }: { camera: Camera; chosen: boolean; onchoose: () => void } =
    $props();
</script>

<li class={chosen ? "camera chosen" : "camera"}>
  <div class="frame">
    {#key chosen}
      <LiveVideo
        cameraId={camera.id}
        name={camera.name}
        {...chosen ? { stream: "main" as const } : {}}
      />
    {/key}
    <button
      class="zoom"
      aria-pressed={chosen}
      aria-label={`Show ${camera.name} at full quality`}
      onclick={onchoose}
    ></button>
  </div>
  <div class="row meta">
    <a class="name" href={`/ui/cameras/${camera.id}`} onclick={link}>{camera.name}</a>
    <a href={`/ui/playback/${camera.id}`} onclick={link} aria-label={`Playback of ${camera.name}`}>
      Playback
    </a>
    <span class="spread"><CameraState state={camera.state} /></span>
  </div>
  {#if camera.state !== "healthy" && camera.state_detail}
    <p class="detail dim">{camera.state_detail}</p>
  {/if}
</li>

<style>
  .camera {
    background: var(--panel);
    border-radius: 6px;
    overflow: hidden;
  }
  .chosen {
    grid-column: 1 / -1;
    order: -1;
  }
  .frame {
    position: relative;
  }
  .zoom,
  .zoom:hover:enabled {
    position: absolute;
    inset: 0;
    width: 100%;
    border: 0;
    border-radius: 0;
    background: none;
    cursor: zoom-in;
  }
  .chosen .zoom {
    cursor: zoom-out;
  }
  .zoom:focus-visible {
    outline-offset: -3px;
  }
  .meta {
    padding: 0.5rem 0.7rem;
  }
  .name {
    font-weight: 600;
    color: var(--text);
  }
  .detail {
    padding: 0 0.7rem 0.6rem;
  }
</style>
