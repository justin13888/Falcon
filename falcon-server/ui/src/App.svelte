<script lang="ts">
  // App shell: header, navigation, the routed view and the source offer. Data
  // sections mount only once the auth store settles (`disabled` under
  // dev-noauth, `authenticated` once somebody signed in), so their
  // first requests carry a credential when one is required. Until then `main`
  // shows first-run setup or the sign-in form in place of every route, so the
  // URL the user opened is the one they land on once signed in.
  import { tick } from "svelte";

  import Toasts from "./components/Toasts.svelte";
  import { auth, logout } from "./lib/auth";
  import { turnOffPush } from "./lib/push";
  import { followCameras } from "./lib/cameras";
  import { loadConfig } from "./lib/config";
  import { connectEvents, streamStatus } from "./lib/events";
  import { clearMe, isAdmin, me, refreshMe } from "./lib/me";
  import { followNotifications, unread } from "./lib/notifications";
  import { install, installOffer } from "./lib/pwa";
  import { link, type Route, route } from "./lib/router";
  import AccountView from "./views/AccountView.svelte";
  import AlertsView from "./views/AlertsView.svelte";
  import CameraSettingsView from "./views/CameraSettingsView.svelte";
  import CamerasView from "./views/CamerasView.svelte";
  import CameraView from "./views/CameraView.svelte";
  import CameraWizardView from "./views/CameraWizardView.svelte";
  import CameraZonesView from "./views/CameraZonesView.svelte";
  import DashboardView from "./views/DashboardView.svelte";
  import ExportsView from "./views/ExportsView.svelte";
  import FacesView from "./views/FacesView.svelte";
  import LoginView from "./views/LoginView.svelte";
  import NotificationsView from "./views/NotificationsView.svelte";
  import PlaybackView from "./views/PlaybackView.svelte";
  import ReviewView from "./views/ReviewView.svelte";
  import SearchView from "./views/SearchView.svelte";
  import SettingsView from "./views/SettingsView.svelte";
  import SetupView from "./views/SetupView.svelte";
  import SystemView from "./views/SystemView.svelte";
  import UsersView from "./views/UsersView.svelte";

  // Build identity, injected into the shell so the AGPL-3.0 s13 source
  // offer renders on first paint -- it is owed to every network user,
  // including one who never authenticates and one whose requests all fail.
  const build = loadConfig();
  const buildLabel = $derived(
    [build.version && `v${build.version}`, build.revision].filter(Boolean).join(" \u00b7 "),
  );

  const ready = $derived($auth.phase === "authenticated" || $auth.phase === "disabled");
  const user = $derived($me?.id ?? $me?.username);

  interface Page {
    path: string;
    title: string;
    views: Route["view"][];
    admin?: boolean;
  }
  const PAGES: Page[] = [
    { path: "/ui", title: "Live", views: ["dashboard"] },
    { path: "/ui/review", title: "Review", views: ["review"] },
    { path: "/ui/search", title: "Search", views: ["search"] },
    {
      path: "/ui/cameras",
      title: "Cameras",
      views: ["cameras", "camera", "camera-new", "camera-settings", "camera-zones", "playback"],
    },
    { path: "/ui/exports", title: "Exports", views: ["exports"] },
    { path: "/ui/alerts", title: "Alerts", views: ["alerts"] },
    { path: "/ui/faces", title: "Faces", views: ["faces"] },
    { path: "/ui/system", title: "System", views: ["system"] },
    { path: "/ui/users", title: "Users", views: ["users"], admin: true },
    { path: "/ui/settings", title: "Settings", views: ["settings"], admin: true },
    { path: "/ui/account", title: "Account", views: ["account"] },
  ];
  const pages = $derived(PAGES.filter((page) => !page.admin || $isAdmin));

  let menuOpen = $state(false);
  let main: HTMLElement | undefined = $state();

  $effect(() => {
    if (!ready) {
      clearMe();
      return;
    }
    const stops = [followCameras()];
    let ended = false;
    // Only then, as an alert that arrives before the caller is known would
    // find nobody listening.
    void refreshMe().finally(() => {
      if (!ended) stops.push(connectEvents());
    });
    return () => {
      ended = true;
      for (const stop of stops) stop();
    };
  });

  $effect(() => (ready && user !== undefined ? followNotifications(user) : undefined));

  let opened = false;
  $effect(() => {
    const page = PAGES.find((p) => p.views.includes($route.view));
    document.title = `${page?.title ?? "Notifications"} · Falcon`;
    menuOpen = false;
    // Moving to another page moves the keyboard and the screen reader there.
    if (opened) void tick().then(() => main?.focus());
    opened = true;
  });

  /** Whoever signs in here next is not to be shown this account's alerts. */
  async function signOut() {
    await turnOffPush().catch(() => {});
    await logout();
  }
</script>

<a class="skip" href="#main">Skip to the content</a>
<header>
  {#if ready}
    <button
      class="menu"
      aria-expanded={menuOpen}
      aria-controls="nav"
      onclick={() => (menuOpen = !menuOpen)}
    >
      Menu
    </button>
  {/if}
  <strong class="brand">Falcon</strong>
  {#if ready && $streamStatus === "retrying"}
    <span class="tag warn" role="status">reconnecting</span>
  {/if}
  <div class="row spread">
    {#if $installOffer !== null}
      {@const offer = $installOffer}
      <button onclick={() => void install(offer)}>Install</button>
    {/if}
    {#if ready}
      <a
        class="button"
        href="/ui/notifications"
        onclick={link}
        aria-label={$unread === 0 ? "Notifications" : `Notifications, ${$unread} new`}
      >
        <svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true">
          <path
            d="M12 3a6 6 0 0 0-6 6v4l-2 3v1h16v-1l-2-3V9a6 6 0 0 0-6-6zm-2 15a2 2 0 0 0 4 0z"
            fill="currentColor"
          />
        </svg>
        {#if $unread > 0}<span>{$unread}</span>{/if}
      </a>
    {/if}
    {#if $auth.phase === "disabled"}
      <span class="dim" title="auth.enabled = false">dev-noauth</span>
    {:else if $auth.phase === "authenticated"}
      {#if $auth.who}<span class="dim who">{$auth.who}</span>{/if}
      <button onclick={() => void signOut()}>Sign out</button>
    {:else if $auth.phase === "pending"}
      <span class="dim">signing in…</span>
    {/if}
  </div>
</header>

<div class="body">
  {#if ready}
    <nav id="nav" aria-label="Main" class={menuOpen ? "open" : ""}>
      <ul class="plain">
        {#each pages as page (page.path)}
          <li>
            <a
              href={page.path}
              onclick={link}
              aria-current={page.views.includes($route.view) ? "page" : undefined}
            >
              {page.title}
            </a>
          </li>
        {/each}
      </ul>
    </nav>
  {/if}
  <main id="main" tabindex="-1" bind:this={main}>
    {#if ready}
      {#if $route.view === "dashboard"}
        <DashboardView />
      {:else if $route.view === "playback"}
        {#key $route}
          <PlaybackView cameraId={$route.cameraId} atMs={$route.atMs} />
        {/key}
      {:else if $route.view === "review"}
        <ReviewView />
      {:else if $route.view === "search"}
        <SearchView />
      {:else if $route.view === "cameras"}
        <CamerasView />
      {:else if $route.view === "camera-new"}
        <CameraWizardView />
      {:else if $route.view === "camera"}
        {#key $route.cameraId}<CameraView cameraId={$route.cameraId} />{/key}
      {:else if $route.view === "camera-settings"}
        {#key $route.cameraId}<CameraSettingsView cameraId={$route.cameraId} />{/key}
      {:else if $route.view === "camera-zones"}
        {#key $route.cameraId}<CameraZonesView cameraId={$route.cameraId} />{/key}
      {:else if $route.view === "exports"}
        <ExportsView />
      {:else if $route.view === "alerts"}
        <AlertsView />
      {:else if $route.view === "notifications"}
        <NotificationsView />
      {:else if $route.view === "faces"}
        <FacesView />
      {:else if $route.view === "system"}
        <SystemView />
      {:else if $route.view === "users"}
        <UsersView />
      {:else if $route.view === "settings"}
        <SettingsView />
      {:else if $route.view === "account"}
        <AccountView />
      {/if}
    {:else if $auth.phase === "setup"}
      <SetupView oidc={build.oidc} />
    {:else if $auth.phase === "unauthenticated" || $auth.phase === "error"}
      <LoginView oidc={build.oidc} localAccounts={build.localAccounts} />
    {/if}
  </main>
</div>

<Toasts />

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
      <a href={build.sourceUrl} rel="license noopener noreferrer" target="_blank">Source code</a>
      {#if !build.revision}
        <span class="dim">(this build recorded no revision)</span>
      {/if}
    </span>
  {:else}
    <span class="dim">Falcon is AGPL-3.0-only; this build recorded no source location.</span>
  {/if}
</footer>

<style>
  .skip {
    position: absolute;
    left: 0.5rem;
    top: -4rem;
    z-index: 4;
    background: var(--panel);
    padding: 0.5rem 0.8rem;
  }
  .skip:focus {
    top: 0.5rem;
  }
  header {
    position: sticky;
    top: 0;
    z-index: 2;
    display: flex;
    align-items: center;
    gap: 0.8rem;
    padding: 0.5rem max(1rem, env(safe-area-inset-right)) 0.5rem
      max(1rem, env(safe-area-inset-left));
    background: var(--panel);
    border-bottom: 1px solid var(--line);
  }
  .brand {
    font-size: 1.1rem;
  }
  .who {
    max-width: 12rem;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .button {
    display: inline-flex;
    align-items: center;
    gap: 0.3rem;
  }
  .body {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    min-height: calc(100vh - 7rem);
  }
  main {
    padding: 1rem;
    outline: none;
    min-width: 0;
  }
  nav {
    display: none;
    background: var(--panel);
    padding: 0.5rem 0;
  }
  nav.open {
    display: block;
  }
  nav a {
    display: block;
    padding: 0.65rem 1rem;
    color: var(--dim);
    text-decoration: none;
    border-left: 3px solid transparent;
  }
  nav a:hover {
    color: var(--text);
  }
  nav a[aria-current] {
    color: var(--text);
    border-left-color: var(--accent);
  }
  footer {
    padding: 0.7rem 1rem calc(0.7rem + env(safe-area-inset-bottom));
    background: var(--panel);
    color: var(--dim);
    font-size: 0.85rem;
  }
  footer a {
    color: inherit;
  }
  @media (max-width: 799px) {
    .who {
      display: none;
    }
  }
  @media (min-width: 800px) {
    .menu {
      display: none;
    }
    .body {
      grid-template-columns: 11rem minmax(0, 1fr);
    }
    /* With nobody signed in there is no navigation beside it. */
    main:only-child {
      grid-column: 1 / -1;
    }
    nav {
      display: block;
      border-right: 1px solid var(--line);
    }
    nav a {
      padding: 0.45rem 1rem;
    }
  }
</style>
