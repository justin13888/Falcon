<script lang="ts">
  // The landing view (ops-ui.md "Live camera grid"): the live grid plus the
  // detection and audio event feeds side by side (S72 — audio events follow
  // the same feed idioms; an empty audio stream is not an error, cv/audio.md).
  import CameraGrid from "../components/CameraGrid.svelte";
  import EventFeed from "../components/EventFeed.svelte";
</script>

<CameraGrid />
<div class="feeds">
  <EventFeed field="detectionEvents" title="Detections" emptyNote="no detections yet" />
  <EventFeed
    field="audioEvents"
    title="Audio events"
    emptyNote="no audio events — the audio subsystem may be disabled"
  />
</div>

<style>
  .feeds {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(20rem, 1fr));
    gap: 1.5rem;
    align-items: start;
  }
</style>
