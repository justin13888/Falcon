<script lang="ts">
  // PTZ control cluster (ops-ui.md "PTZ controls", S75 UI): press-and-hold
  // pan/tilt arrows and zoom drive `ptzContinuousMove`, release sends
  // `ptzStop`; presets come from `ptzPresets` and recall via `ptzGotoPreset`
  // (api/graphql.md D9). Pan and tilt travel together — ONVIF's PanTilt is
  // one element — so every move supplies both axes. Rendered only for
  // cameras whose `ptzSupported` is true, and only for admins (the
  // mutations are admin-gated; the UI hides what the server would refuse).
  import { onMount } from "svelte";

  import { describeError, gql } from "../lib/graphql";

  let { cameraId }: { cameraId: string } = $props();

  /** Continuous-move velocity for held buttons: half speed on the axis. */
  const VELOCITY = 0.5;
  /** Deadman timeout: the device stops on its own if the stop is lost. */
  const TIMEOUT_SECONDS = 5;

  interface Preset {
    token: string;
    name: string | null;
  }

  let presets = $state<Preset[]>([]);
  let error = $state<string | null>(null);
  let moving = $state(false);

  onMount(() => {
    void gql<{ ptzPresets: Preset[] }>(
      "query ($id: ID!) { ptzPresets(cameraId: $id) { token name } }",
      { id: cameraId },
    )
      .then((data) => (presets = data.ptzPresets))
      .catch((e: unknown) => {
        // A configured endpoint whose device answers no PTZ service surfaces
        // here; the arrows stay usable so the mutation error is visible too.
        error = describeError(e);
      });
    // Never leave a camera moving because the component unmounted mid-hold.
    return () => {
      if (moving) void stop();
    };
  });

  async function move(pan: number, tilt: number, zoom: number | null) {
    error = null;
    moving = true;
    try {
      await gql<{ ptzContinuousMove: boolean }>(
        `mutation ($input: PtzContinuousMoveInput!) { ptzContinuousMove(input: $input) }`,
        {
          input: {
            cameraId,
            ...(zoom === null ? { pan, tilt } : { zoom }),
            timeoutSeconds: TIMEOUT_SECONDS,
          },
        },
      );
    } catch (e) {
      error = describeError(e);
      moving = false;
    }
  }

  async function stop() {
    moving = false;
    try {
      await gql<{ ptzStop: boolean }>(
        `mutation ($input: PtzStopInput!) { ptzStop(input: $input) }`,
        { input: { cameraId } },
      );
    } catch (e) {
      error = describeError(e);
    }
  }

  async function recall(token: string) {
    error = null;
    try {
      await gql<{ ptzGotoPreset: boolean }>(
        `mutation ($id: ID!, $token: String!) { ptzGotoPreset(cameraId: $id, presetToken: $token) }`,
        { id: cameraId, token },
      );
    } catch (e) {
      error = describeError(e);
    }
  }

  /** Wire a button as press-and-hold: down starts the move, any release stops. */
  function hold(pan: number, tilt: number, zoom: number | null) {
    return {
      onpointerdown: (e: PointerEvent) => {
        (e.currentTarget as HTMLButtonElement).setPointerCapture(e.pointerId);
        void move(pan, tilt, zoom);
      },
      onpointerup: () => void stop(),
      onpointercancel: () => void stop(),
    };
  }
</script>

<div class="ptz">
  <h3>PTZ</h3>
  <div class="cluster">
    <div class="pad">
      <span></span>
      <button title="tilt up" {...hold(0, VELOCITY, null)}>▲</button>
      <span></span>
      <button title="pan left" {...hold(-VELOCITY, 0, null)}>◀</button>
      <span class="dot"></span>
      <button title="pan right" {...hold(VELOCITY, 0, null)}>▶</button>
      <span></span>
      <button title="tilt down" {...hold(0, -VELOCITY, null)}>▼</button>
      <span></span>
    </div>
    <div class="zoom">
      <button title="zoom in" {...hold(0, 0, VELOCITY)}>+</button>
      <button title="zoom out" {...hold(0, 0, -VELOCITY)}>−</button>
    </div>
  </div>
  {#if presets.length > 0}
    <div class="presets">
      {#each presets as preset (preset.token)}
        <button onclick={() => void recall(preset.token)}>{preset.name ?? preset.token}</button>
      {/each}
    </div>
  {/if}
  {#if error !== null}
    <p class="error">{error}</p>
  {/if}
</div>

<style>
  .ptz h3 {
    margin: 0 0 0.4rem;
    font-size: 0.95rem;
  }
  .cluster {
    display: flex;
    gap: 1rem;
    align-items: center;
  }
  .pad {
    display: grid;
    grid-template-columns: repeat(3, 2.2rem);
    grid-auto-rows: 2.2rem;
    gap: 0.2rem;
  }
  .zoom {
    display: grid;
    gap: 0.2rem;
  }
  .pad button,
  .zoom button,
  .presets button {
    background: var(--panel);
    border: 1px solid var(--accent);
    color: var(--accent);
    border-radius: 4px;
    font: inherit;
    cursor: pointer;
    touch-action: none;
    user-select: none;
  }
  .zoom button {
    width: 2.2rem;
    height: 2.2rem;
  }
  .pad button:hover,
  .zoom button:hover,
  .presets button:hover {
    background: var(--accent);
    color: var(--bg);
  }
  .dot {
    align-self: center;
    justify-self: center;
    width: 0.4rem;
    height: 0.4rem;
    border-radius: 50%;
    background: var(--dim);
  }
  .presets {
    display: flex;
    gap: 0.3rem;
    flex-wrap: wrap;
    margin-top: 0.5rem;
  }
  .presets button {
    padding: 0.15rem 0.6rem;
  }
  .error {
    margin: 0.4rem 0 0;
  }
</style>
