<script lang="ts">
  // App shell: header (title, nav, readiness chips, auth state) + the routed
  // view. Data sections mount only once the auth store settles (`disabled`
  // under dev-noauth, `authenticated` after a password sign-in or PKCE) so
  // their seed requests carry a credential when one is required
  // (ops-ui.md). Until then `main` shows first-run setup or the sign-in
  // form in place of every route, so the URL the user opened is the one
  // they land on once signed in. Routing is the hand-rolled history router
  // in lib/router.ts — every path resolves on hard reload via the server's
  // SPA fallback.
  import { auth, logout, oidcConfigured } from "./lib/auth";
  import { clearMe, refreshMe } from "./lib/me";
  import { link, route } from "./lib/router";
  import ReadinessStrip from "./components/ReadinessStrip.svelte";
  import CameraDetailView from "./views/CameraDetailView.svelte";
  import CamerasView from "./views/CamerasView.svelte";
  import DashboardView from "./views/DashboardView.svelte";
  import FacesView from "./views/FacesView.svelte";
  import LoginView from "./views/LoginView.svelte";
  import PlaybackView from "./views/PlaybackView.svelte";
  import SetupView from "./views/SetupView.svelte";
  import { loadConfig } from "./lib/config";

  // Build identity, injected into the shell so the AGPL-3.0 s13 source
  // offer renders on first paint -- it is owed to every network user,
  // including one who never authenticates and one whose requests all fail.
  const build = loadConfig();
  const buildLabel = $derived(
    [build.version && `v${build.version}`, build.revision].filter(Boolean).join(" \u00b7 "),
  );

  const ready = $derived($auth.phase === "authenticated" || $auth.phase === "disabled");

  const oidc = oidcConfigured(build);

  $effect(() => {
    if (ready) void refreshMe();
    else clearMe();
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
    {:else if $auth.phase === "setup"}
      <span class="dim">first-run setup</span>
    {:else if $auth.phase === "error"}
      <span class="error" title={$auth.detail}>sign-in failed</span>
    {/if}
  </div>
</header>

<main>
  {#if ready}
    {#if $route.view === "dashboard"}
      <DashboardView />
    {:else if $route.view === "playback"}
      <PlaybackView cameraId={$route.cameraId} atMs={$route.atMs} />
    {:else if $route.view === "cameras"}
      <CamerasView />
    {:else if $route.view === "camera"}
      <CameraDetailView cameraId={$route.cameraId} />
    {:else if $route.view === "faces"}
      <FacesView />
    {/if}
  {:else if $auth.phase === "setup"}
    <SetupView />
  {:else if $auth.phase === "unauthenticated" || $auth.phase === "error"}
    <LoginView {oidc} />
  {/if}
</main>

<!--
  AGPL-3.0 section 13: a user interacting with Falcon over a network must be
  offered the Corresponding Source of the version they are talking to. The
  version and revision are what make the offer specific to this build; a
  bare repository link would not identify what is running. Rendered
  unconditionally, and never gated on auth.
-->
<footer>
  {#if build.sourceUrl}
    <span>
      Falcon{#if buildLabel}&nbsp;{buildLabel}{/if} &mdash;
      {build.license ?? "AGPL-3.0-only"}.
      <a href={build.sourceUrl} rel="license noopener noreferrer" target="_blank">
        Source code
      </a>
      {#if !build.revision}
        <span class="dim">(this build recorded no revision)</span>
      {/if}
    </span>
  {:else}
    <span class="dim">
      Falcon is AGPL-3.0-only; this build recorded no source location.
    </span>
  {/if}
</footer>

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
  footer {
    /* Matches the header's treatment (panel fill, no rule) -- app.css
       defines no border token. */
    margin-top: 1rem;
    padding: 0.7rem 1rem;
    background: var(--panel);
    color: var(--dim);
    font-size: 0.8rem;
  }
  footer a {
    color: inherit;
  }
  footer a:hover {
    color: var(--text);
  }
</style>
