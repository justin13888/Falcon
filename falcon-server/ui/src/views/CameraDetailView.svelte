<script lang="ts">
  // One camera's operator page: the live player with the motion-zone editor
  // drawn over it (ops-ui.md "Motion zone editing", S77 UI) and — only when
  // the camera reports `ptzSupported` and the user is an admin — the PTZ
  // control cluster (ops-ui.md "PTZ controls", S75 UI). Both zone mutations
  // and PTZ are admin-gated server-side; the UI hides what would be refused.
  import { onMount } from "svelte";

  import PtzControls from "../components/PtzControls.svelte";
  import ZoneEditor from "../components/ZoneEditor.svelte";
  import { describeError, gql } from "../lib/graphql";
  import { isAdmin } from "../lib/me";
  import { link } from "../lib/router";
  import type { EditableZone } from "../lib/zones";

  let { cameraId }: { cameraId: string } = $props();

  interface CameraDetail {
    id: string;
    name: string;
    url: string;
    transport: string;
    state: string;
    stateDetail: string | null;
    ptzSupported: boolean;
    zones: { name: string; polygon: number[][]; sensitivity: number | null }[];
    zonesSource: "CONFIG" | "MUTATION";
  }

  let camera = $state<CameraDetail | null>(null);
  let error = $state<string | null>(null);

  let video: HTMLVideoElement | undefined = $state();
  let hls: HlsPlayer | null = null;

  async function load() {
    try {
      const data = await gql<{ camera: CameraDetail | null }>(
        `query ($id: ID!) {
          camera(id: $id) {
            id name url transport state stateDetail ptzSupported zonesSource
            zones { name polygon sensitivity }
          }
        }`,
        { id: cameraId },
      );
      camera = data.camera;
      error = data.camera === null ? "camera not found" : null;
    } catch (e) {
      error = describeError(e);
    }
  }

  const editableZones = $derived<EditableZone[]>(
    (camera?.zones ?? []).map((z) => ({
      name: z.name,
      polygon: z.polygon
        .filter((v): v is [number, number] => v.length === 2)
        .map((v) => [v[0], v[1]] as [number, number]),
      sensitivity: z.sensitivity,
    })),
  );

  $effect(() => {
    // Attach the live player once the camera (and thus the <video>) exists.
    if (!video || camera === null) return;
    const src = `/streams/${camera.id}/master.m3u8`;
    if (video.canPlayType("application/vnd.apple.mpegurl")) {
      video.src = src; // Safari native HLS
      return;
    }
    if (window.Hls?.isSupported()) {
      hls?.destroy();
      hls = new window.Hls({ liveDurationInfinity: true });
      hls.loadSource(src);
      hls.attachMedia(video);
    }
    return () => {
      hls?.destroy();
      hls = null;
    };
  });

  onMount(() => void load());
</script>

<section>
  {#if error !== null}
    <p class="error">{error}</p>
  {:else if camera === null}
    <p class="dim">loading…</p>
  {:else}
    <h2>
      {camera.name}
      <span class="state {camera.state.toLowerCase()}" title={camera.stateDetail ?? ""}>
        {camera.state.toLowerCase()}
      </span>
      <a class="dim playback-link" href={`/ui/playback/${camera.id}`} onclick={link}>playback →</a>
    </h2>
    <p class="dim meta">{camera.url} · {camera.transport}{camera.ptzSupported ? " · PTZ" : ""}</p>

    <ZoneEditor
      cameraId={camera.id}
      zones={editableZones}
      zonesSource={camera.zonesSource}
      onChanged={() => void load()}
    >
      <!-- svelte-ignore a11y_media_has_caption -- live surveillance streams carry no captions -->
      <video bind:this={video} muted autoplay playsinline controls></video>
    </ZoneEditor>

    {#if camera.ptzSupported && $isAdmin}
      <div class="ptz-wrap">
        <PtzControls cameraId={camera.id} />
      </div>
    {/if}
  {/if}
</section>

<style>
  h2 {
    display: flex;
    gap: 0.7rem;
    align-items: baseline;
  }
  .meta {
    margin: 0 0 0.6rem;
    overflow-wrap: anywhere;
  }
  video {
    width: 100%;
    aspect-ratio: 16/9;
    background: #000;
    display: block;
    border-radius: 6px;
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
  .playback-link {
    margin-left: auto;
    text-decoration: none;
    font-size: 0.9rem;
  }
  .playback-link:hover {
    color: var(--accent);
  }
  .ptz-wrap {
    margin-top: 1rem;
  }
</style>
