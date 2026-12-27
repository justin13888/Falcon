<script lang="ts">
  // Talk through a camera's speaker: hold the button, speak, let go. For
  // those who cannot hold a button, one press starts and another sends.
  import { onDestroy } from "svelte";

  import { MAX_SECONDS, Talk } from "../lib/talk";

  let { cameraId, name }: { cameraId: string; name: string } = $props();

  /** How far beside the button a finger may drift and still send, in CSS pixels. */
  const DRIFT = 40;
  const BY_PRESS = "Press once to start and again to send";
  const INTERRUPTED = "Nothing was sent: talking was interrupted.";

  // svelte-ignore state_referenced_locally: the page makes a new button for another camera.
  const talk = new Talk(cameraId);
  const { state: talking } = talk;
  const phase = $derived($talking.phase);
  const live = $derived(phase === "recording" || phase === "full");

  let button: HTMLButtonElement;
  let byPress = $state(false);
  /** Whether the button was activated by something that cannot hold it. */
  let hinted = $state(false);
  /** The pointer or the key that holds the button. */
  let holder: number | string | null = null;

  const status = $derived.by(() => {
    switch (phase) {
      case "asking":
        return "Waiting for the microphone…";
      case "recording":
        return byPress
          ? "Recording. Press again to send."
          : "Recording. Let go to send. Slide away or press Escape to discard.";
      case "full":
        return `${MAX_SECONDS} seconds is the most, and the microphone is off. ${byPress ? "Press again" : "Let go"} to send.`;
      case "sending":
        return `Sending to ${name}…`;
      default:
        if (hinted) return `Hold the button while you speak, or choose “${BY_PRESS}”.`;
        return $talking.failed ? "" : ($talking.note ?? "");
    }
  });

  function hold(by: number | string) {
    if (holder !== null) return;
    holder = by;
    hinted = false;
    void talk.press();
  }

  function letGo(by: number | string, send: boolean) {
    if (holder !== by) return;
    holder = null;
    if (send) void talk.release();
    else talk.discard("Nothing was sent: you let go away from the button.");
  }

  function interrupt() {
    holder = null;
    talk.discard(INTERRUPTED);
  }

  function pointerdown(event: PointerEvent) {
    if (byPress || !event.isPrimary || event.button !== 0) return;
    // Its release counts wherever it happens.
    button.setPointerCapture(event.pointerId);
    hold(event.pointerId);
  }

  function pointerup(event: PointerEvent) {
    const box = button.getBoundingClientRect();
    const near =
      event.clientX >= box.left - DRIFT &&
      event.clientX <= box.right + DRIFT &&
      event.clientY >= box.top - DRIFT &&
      event.clientY <= box.bottom + DRIFT;
    letGo(event.pointerId, near);
  }

  const holds = (event: KeyboardEvent) => event.key === " " || event.key === "Enter";

  function keydown(event: KeyboardEvent) {
    if (!holds(event)) return;
    if (!byPress) {
      event.preventDefault();
      if (!event.repeat) hold(event.key);
    } else if (event.repeat) {
      // A held Enter would press again and again.
      event.preventDefault();
    }
  }

  function keyup(event: KeyboardEvent) {
    if (byPress || !holds(event)) return;
    event.preventDefault();
    letGo(event.key, true);
  }

  function click(event: MouseEvent) {
    // Assistive technology activates a button with a click and no pointer.
    if (!byPress) hinted = event.detail === 0;
    else if (phase === "idle") void talk.press();
    else void talk.release();
  }

  function stop() {
    talk.stop();
    // This button is about to go, and the focus with it.
    button.focus();
  }

  onDestroy(() => talk.stop());
</script>

<svelte:window
  onkeydown={(event) => {
    if (event.key !== "Escape") return;
    holder = null;
    talk.discard();
  }}
  onblur={() => {
    // The browser's own question about the microphone takes the focus too.
    if (!byPress || live) interrupt();
  }}
  onpagehide={() => talk.stop()}
/>
<svelte:document
  onvisibilitychange={() => {
    if (document.hidden) interrupt();
  }}
/>

<section class="panel stack" aria-labelledby="talk-heading">
  <h2 id="talk-heading">Talk</h2>
  <div class="row">
    <button
      bind:this={button}
      class="talk"
      class:recording={phase === "recording"}
      class:hold={!byPress}
      aria-disabled={phase === "sending"}
      aria-describedby="talk-help"
      onpointerdown={pointerdown}
      onpointerup={pointerup}
      onpointercancel={interrupt}
      onkeydown={keydown}
      onkeyup={keyup}
      onclick={click}
      onblur={() => {
        // Without holding, the focus may go on to Discard.
        if (!byPress) interrupt();
      }}
      oncontextmenu={(event) => event.preventDefault()}
    >
      {#if !byPress}
        Hold to talk
      {:else if live}
        Send
      {:else}
        Start talking
      {/if}
    </button>
    {#if phase === "sending"}
      <button onclick={stop}>Stop</button>
    {:else if byPress && live}
      <button onclick={stop}>Discard</button>
    {/if}
    <label class="check">
      <input type="checkbox" bind:checked={byPress} onchange={() => (hinted = false)} disabled={phase !== "idle"} />
      {BY_PRESS}
    </label>
  </div>
  <p class="dim" id="talk-help">
    Up to {MAX_SECONDS} seconds, played by the camera once you have finished.
  </p>
  <p role="status">{status}</p>
  {#if $talking.failed}<p class="error" role="alert">{$talking.note}</p>{/if}
</section>

<style>
  .talk {
    min-height: 3rem;
    min-width: 9rem;
  }
  /* Holding is not the start of a scroll, a selection or a menu. */
  .hold {
    touch-action: none;
    user-select: none;
    -webkit-user-select: none;
    -webkit-touch-callout: none;
  }
  .talk.recording,
  .talk.recording:hover:enabled {
    color: var(--bg);
    background: var(--bad);
    border-color: var(--bad);
  }
  [aria-disabled="true"] {
    opacity: 0.55;
  }
</style>
