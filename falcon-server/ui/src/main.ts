// Entry point. Every path under /ui serves this same shell via the server's
// SPA fallback; client-side routing lives in lib/router.ts. The one path
// handled before the app mounts is /ui/auth/callback — the PKCE redirect
// target, a static route no axum handler parses (api/auth.md D5).
import { mount } from "svelte";

import App from "./App.svelte";
import { completeLogin, initAuth } from "./lib/auth";
import { loadConfig } from "./lib/config";
import { setUpPwa } from "./lib/pwa";

import "./app.css";

async function boot(): Promise<void> {
  const config = loadConfig();
  if (location.pathname === "/ui/auth/callback") {
    const relayedToParent = await completeLogin(config);
    if (relayedToParent) return; // silent-renew iframe: render nothing
  } else {
    await initAuth(config);
  }
  setUpPwa();
  const target = document.getElementById("app");
  if (!target) throw new Error("missing #app mount point");
  mount(App, { target });
}

void boot();
