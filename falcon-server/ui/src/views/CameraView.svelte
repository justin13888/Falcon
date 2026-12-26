<script lang="ts">
  // One camera live at full quality, how it is doing, and the way to
  // everything about it.
  import { onMount } from "svelte";

  import CameraState from "../components/CameraState.svelte";
  import LiveVideo from "../components/LiveVideo.svelte";
  import TalkButton from "../components/TalkButton.svelte";
  import { all, api, ok, type Schemas } from "../lib/api";
  import { cameras } from "../lib/cameras";
  import { dateTime, duration } from "../lib/format";
  import { canOperate, isAdmin } from "../lib/me";
  import { link } from "../lib/router";
  import { Task } from "../lib/task.svelte";

  let { cameraId }: { cameraId: string } = $props();

  const camera = $derived($cameras?.find((c) => c.id === cameraId));
  let health = $state<Schemas["CameraHealth"] | null>(null);
  let snapshot = $state<string | null>(null);
  let release = () => {};
  const snapping = new Task();

  async function readHealth() {
    try {
      const rows = await all((limit, offset) =>
        ok(api.GET("/api/system/camera-health", { params: { query: { limit, offset } } })),
      );
      health = rows.find((row) => row.camera_id === cameraId) ?? null;
    } catch {
      // The measurements are an extra: the camera's state above still stands.
      health = null;
    }
  }

  async function takeSnapshot() {
    await snapping.run(async () => {
      // Asked for here so that a refusal is a sentence and not a broken image.
      const blob = await ok<Blob>(
        api.GET("/api/cameras/{camera_id}/snapshot", {
          params: { path: { camera_id: cameraId } },
          parseAs: "blob",
        }),
      );
      const taken = URL.createObjectURL(blob);
      release();
      release = () => URL.revokeObjectURL(taken);
      snapshot = taken;
    });
  }

  onMount(() => {
    void readHealth();
    const timer = setInterval(() => void readHealth(), 10_000);
    return () => {
      clearInterval(timer);
      release();
    };
  });
</script>

<div class="page">
  {#if camera === undefined}
    <h1>Camera</h1>
    <p class="dim">{$cameras === null ? "Loading…" : "There is no such camera."}</p>
  {:else}
    <div class="row">
      <h1>{camera.name}</h1>
      <CameraState state={camera.state} />
    </div>
    {#if camera.state !== "healthy" && camera.state_detail}
      <p class="warn">{camera.state_detail}</p>
    {/if}
    <LiveVideo {cameraId} name={camera.name} stream="main" controls />
    <nav class="row" aria-label="This camera">
      <a class="button" href={`/ui/playback/${cameraId}`} onclick={link}>Playback</a>
      {#if $isAdmin}
        <a class="button" href={`/ui/cameras/${cameraId}/zones`} onclick={link}>Zones and masks</a>
        <a class="button" href={`/ui/cameras/${cameraId}/settings`} onclick={link}>Settings</a>
      {/if}
      <button onclick={() => void takeSnapshot()} disabled={snapping.busy}>Take snapshot</button>
    </nav>
    {#if camera.settings.talkback_enabled && $canOperate}
      {#key cameraId}<TalkButton {cameraId} name={camera.name} />{/key}
    {/if}
    {#if snapping.error !== null}<p class="error" role="alert">{snapping.error}</p>{/if}
    {#if snapshot !== null}
      <figure class="stack">
        <img src={snapshot} alt={`Snapshot of ${camera.name}`} />
        <figcaption>
          <a href={snapshot} download={`${camera.name}.jpg`}>Save the snapshot</a>
        </figcaption>
      </figure>
    {/if}
    {#if health !== null}
      <section class="panel">
        <h2>Health</h2>
        <dl>
          <dt>Frame rate</dt>
          <dd>{health.fps == null ? "not measured" : `${health.fps.toFixed(1)} fps`}</dd>
          <dt>Bit rate</dt>
          <dd>
            {health.bitrate_bps == null
              ? "not measured"
              : `${(health.bitrate_bps / 1e6).toFixed(2)} Mbit/s`}
          </dd>
          <dt>Gaps</dt>
          <dd>
            {health.gaps
              ? `${health.gaps.count}, ${duration(health.gaps.total_seconds)} in all`
              : "not measured"}
          </dd>
          <dt>Last footage</dt>
          <dd>{health.last_footage_at ? dateTime(health.last_footage_at) : "none"}</dd>
          <dt>Analysed</dt>
          <dd>{health.analysis_rate ? `${health.analysis_rate.fps.toFixed(1)} fps` : "no"}</dd>
        </dl>
      </section>
    {/if}
  {/if}
</div>

<style>
  figure {
    margin: 0;
  }
  dl {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: 0.3rem 1rem;
    margin: 0;
  }
  dt {
    color: var(--dim);
  }
  dd {
    margin: 0;
  }
</style>
