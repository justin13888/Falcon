<script lang="ts">
  // What checking a camera found (adr/0078), worst first.
  import type { Schemas } from "../lib/api";
  import { words } from "../lib/format";

  let { check }: { check: Schemas["CameraCheck"] } = $props();

  const TITLES: Record<Schemas["CameraCheckId"], string> = {
    rtsp_main: "The main stream answers",
    codec: "Codec",
    gop: "Keyframe interval",
    b_frames: "No B-frames",
    rtsp_sub: "The substream answers",
    analysis_source: "A stream to analyse",
    record: "Records, and plays back",
    decode: "Decodes",
    motion: "Motion detection",
    inference: "Object detection",
    snapshot: "Stills",
    onvif_device: "ONVIF device",
    onvif_events: "ONVIF events",
  };
  const VERDICTS: Record<Schemas["CameraCheckStatus"], string> = {
    pass: "This camera works with Falcon.",
    warn: "Falcon can record this camera, with something degraded.",
    fail: "Falcon cannot record this camera.",
    skip: "Nothing was checked.",
  };
  const TONES = { pass: "ok", warn: "warn", fail: "bad", skip: "dim" };
  const ORDER = ["fail", "warn", "pass", "skip"];

  const sorted = $derived(
    [...check.checks].sort((a, b) => ORDER.indexOf(a.status) - ORDER.indexOf(b.status)),
  );
  const streams = $derived(
    [
      { name: "Main stream", stream: check.main },
      { name: "Substream", stream: check.substream },
    ].flatMap(({ name, stream }) => (stream?.reachable ? [{ name, stream }] : [])),
  );
</script>

<div class="stack">
  <p class={TONES[check.verdict]} role="status"><strong>{VERDICTS[check.verdict]}</strong></p>
  {#each streams as { name, stream } (name)}
    <p class="dim">
      {name}: {stream.codec ?? "unknown codec"}, {stream.width ?? "?"}×{stream.height ?? "?"}{#if stream.framerate != null},
        {stream.framerate.toFixed(1)} fps{/if}{#if stream.keyframe_interval_seconds != null}, a
        keyframe every {stream.keyframe_interval_seconds.toFixed(1)} s{/if}
    </p>
  {/each}
  <ul class="plain lines">
    {#each sorted as result (result.id)}
      <li>
        <span class="tag {TONES[result.status]}">{result.status}</span>
        <span>{TITLES[result.id]}</span>
        {#if result.codes.length > 0}
          <span class="dim">{result.codes.map(words).join(", ")}</span>
        {/if}
        {#if result.detail}<span class="dim detail">{result.detail}</span>{/if}
      </li>
    {/each}
  </ul>
</div>

<style>
  .detail {
    flex-basis: 100%;
  }
</style>
