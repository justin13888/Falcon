<script lang="ts">
  // One camera tile: muted autoplaying live HLS on the same-origin master
  // playlist (relative URL — ops-ui.md A1). Safari plays HLS natively; every
  // other browser goes through the vendored hls.js (window.Hls). Cameras in a
  // non-streaming state render their stateDetail instead of an endlessly
  // retrying player. All text renders through Svelte's escaping — the old
  // app.js interpolated stateDetail into innerHTML (latent XSS); no {@html}
  // anywhere in this tree.
  import { onMount } from "svelte";

  import { link } from "../lib/router";
  import type { Camera } from "./CameraGrid.svelte";

  let { camera }: { camera: Camera } = $props();

  let video: HTMLVideoElement | undefined = $state();

  onMount(() => {
    if (!video) return;
    const src = `/streams/${camera.id}/master.m3u8`;
    if (video.canPlayType("application/vnd.apple.mpegurl")) {
      video.src = src; // Safari native HLS
      return;
    }
    if (window.Hls?.isSupported()) {
      const hls = new window.Hls({ liveDurationInfinity: true });
      hls.loadSource(src);
      hls.attachMedia(video);
      return () => hls.destroy();
    }
    return;
  });
</script>

<div class="camera">
  <!-- svelte-ignore a11y_media_has_caption -- live surveillance streams carry no captions -->
  <video bind:this={video} muted autoplay playsinline controls></video>
  <div class="meta">
    <a class="name" href={`/ui/cameras/${camera.id}`} onclick={link}>{camera.name}</a>
    <a class="dim" href={`/ui/playback/${camera.id}`} onclick={link}>playback</a>
    <span class="state {camera.state.toLowerCase()}" title={camera.stateDetail ?? ""}>
      {camera.state.toLowerCase()}
    </span>
  </div>
  {#if camera.state !== "HEALTHY" && camera.stateDetail}
    <p class="detail dim">{camera.stateDetail}</p>
  {/if}
</div>

<style>
  .camera {
    background: var(--panel);
    border-radius: 6px;
    overflow: hidden;
  }
  video {
    width: 100%;
    aspect-ratio: 16/9;
    background: #000;
    display: block;
  }
  .meta {
    display: flex;
    gap: 0.5rem;
    padding: 0.45rem 0.6rem;
    align-items: baseline;
  }
  .name {
    font-weight: 600;
    color: var(--text);
    text-decoration: none;
  }
  .name:hover {
    color: var(--accent);
  }
  a.dim {
    text-decoration: none;
  }
  a.dim:hover {
    color: var(--accent);
  }
  .state {
    margin-left: auto;
  }
  .state.healthy {
    color: var(--ok);
  }
  .state.connecting,
  .state.degraded {
    color: var(--warn);
  }
  .state.unhealthy,
  .state.disabled {
    color: var(--bad);
  }
  .detail {
    margin: 0;
    padding: 0 0.6rem 0.5rem;
    overflow-wrap: anywhere;
  }
</style>
