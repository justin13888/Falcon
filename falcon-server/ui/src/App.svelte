<script lang="ts">
  // App shell: header (title, readiness chips, auth state) + the live grid
  // and detection feed. Data sections mount only once the auth store settles
  // (`disabled` under dev-noauth, `authenticated` after PKCE) so their
  // seed queries carry a token when one is required (ops-ui.md).
  import { auth, login, logout } from "./lib/auth";
  import CameraGrid from "./components/CameraGrid.svelte";
  import EventFeed from "./components/EventFeed.svelte";
  import ReadinessStrip from "./components/ReadinessStrip.svelte";

  const ready = $derived($auth.phase === "authenticated" || $auth.phase === "disabled");
</script>

<header>
  <h1>Falcon <span class="dim">ops</span></h1>
  <ReadinessStrip />
  <div class="auth">
    {#if $auth.phase === "disabled"}
      <span class="dim" title="auth.enabled = false">dev-noauth</span>
    {:else if $auth.phase === "authenticated"}
      {#if $auth.who}<span class="dim who">{$auth.who}</span>{/if}
      <button onclick={() => void logout()}>Sign out</button>
    {:else if $auth.phase === "pending"}
      <span class="dim">signing in…</span>
    {:else}
      {#if $auth.phase === "error"}
        <span class="error" title={$auth.detail}>login failed</span>
      {/if}
      <button onclick={() => void login()}>Sign in</button>
    {/if}
  </div>
</header>

<main>
  {#if ready}
    <CameraGrid />
    <EventFeed />
  {:else if $auth.phase === "unauthenticated"}
    <p class="dim">Sign in with your identity provider to view cameras and events.</p>
  {/if}
</main>

<style>
  header {
    display: flex;
    align-items: center;
    gap: 1rem;
    padding: 0.6rem 1rem;
    background: var(--panel);
    flex-wrap: wrap;
  }
  .auth {
    margin-left: auto;
    display: flex;
    align-items: center;
    gap: 0.6rem;
  }
  .auth button {
    background: none;
    border: 1px solid var(--accent);
    color: var(--accent);
    border-radius: 4px;
    padding: 0.2rem 0.7rem;
    font: inherit;
    cursor: pointer;
  }
  .auth button:hover {
    background: var(--accent);
    color: var(--bg);
  }
  .who {
    max-width: 18rem;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  main {
    padding: 1rem;
    display: grid;
    gap: 1.5rem;
  }
</style>
