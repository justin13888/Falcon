<script lang="ts">
  // A camera's muted live stream (lib/live.ts), played only while it is on
  // screen: a phone scrolls past more cameras than it can decode.
  import { playLive } from "../lib/live";
  import { whileVisible } from "../lib/visible";

  let {
    cameraId,
    name,
    stream,
    controls = false,
  }: { cameraId: string; name: string; stream?: "sub" | "main"; controls?: boolean } = $props();

  let video: HTMLVideoElement | undefined = $state();
</script>

<!-- svelte-ignore a11y_media_has_caption -- live surveillance streams carry no captions -->
<video
  bind:this={video}
  {@attach whileVisible(() => (video ? playLive(video, cameraId, stream) : undefined))}
  aria-label={`${name}, live`}
  muted
  autoplay
  playsinline
  {controls}
></video>

<style>
  video {
    width: 100%;
    aspect-ratio: 16/9;
    background: #000;
  }
</style>
