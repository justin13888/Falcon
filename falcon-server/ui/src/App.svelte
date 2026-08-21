<script lang="ts">
  // App shell: header (title, nav, readiness chips, auth state) + the routed
  // view. Data sections mount only once the auth store settles (`disabled`
  // under dev-noauth, `authenticated` after PKCE) so their seed queries carry
  // a token when one is required (ops-ui.md). Routing is the hand-rolled
  // history router in lib/router.ts — every path resolves on hard reload via
  // the server's SPA fallback.
  import { auth, login, logout } from "./lib/auth";
  import { refreshMe } from "./lib/me";
  import { link, route } from "./lib/router";
  import ReadinessStrip from "./components/ReadinessStrip.svelte";
  import CameraDetailView from "./views/CameraDetailView.svelte";
  import CamerasView from "./views/CamerasView.svelte";
  import DashboardView from "./views/DashboardView.svelte";
  import FacesView from "./views/FacesView.svelte";
  import PlaybackView from "./views/PlaybackView.svelte";

  const ready = $derived($auth.phase === "authenticated" || $auth.phase === "disabled");

  $effect(() => {
    if (ready) void refreshMe();
  });
</script>

<header>
  <h1>Falcon <span class="dim">ops</span></h1>
  <nav>
    <a href="/ui" onclick={link} class={$route.view === "dashboard" ? "active" : ""}>Live</a>
    <a
      href="/ui/cameras"
      onclick={link}
      class={$route.view === "cameras" || $route.view === "camera" ? "active" : ""}
    >
      Cameras
    </a>
    <a href="/ui/faces" onclick={link} class={$route.view === "faces" ? "active" : ""}>Faces</a>
  </nav>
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
    {#if $route.view === "dashboard"}
      <DashboardView />
    {:else if $route.view === "playback"}
      <PlaybackView cameraId={$route.cameraId} />
    {:else if $route.view === "cameras"}
      <CamerasView />
    {:else if $route.view === "camera"}
      <CameraDetailView cameraId={$route.cameraId} />
    {:else if $route.view === "faces"}
      <FacesView />
    {/if}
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
  nav {
    display: flex;
    gap: 0.7rem;
  }
  nav a {
    color: var(--dim);
    text-decoration: none;
    padding: 0.1rem 0.2rem;
    border-bottom: 2px solid transparent;
  }
  nav a:hover {
    color: var(--text);
  }
  nav a.active {
    color: var(--text);
    border-bottom-color: var(--accent);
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
    align-content: start;
  }
</style>
