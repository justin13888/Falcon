<script lang="ts">
  import { dismiss, notificationHref, toasts } from "../lib/notifications";
  import { link } from "../lib/router";
</script>

<!-- Always there, as a region that appears with its text is not read out. -->
<div class="toasts" role="status">
  {#each $toasts as toast (toast.id)}
    <div class="toast row">
      <a href={notificationHref(toast)} onclick={link}>{toast.title}</a>
      <span>{toast.body}</span>
      <button
        class="spread"
        aria-label={`Dismiss ${toast.title}`}
        onclick={() => dismiss(toast.id)}
      >
        ×
      </button>
    </div>
  {/each}
</div>

<style>
  .toasts {
    position: fixed;
    right: 1rem;
    bottom: calc(1rem + env(safe-area-inset-bottom));
    display: grid;
    gap: 0.5rem;
    width: min(24rem, calc(100vw - 2rem));
    z-index: 3;
  }
  .toast {
    background: var(--panel);
    border: 1px solid var(--warn);
    border-radius: 6px;
    padding: 0.7rem 0.9rem;
  }
</style>
