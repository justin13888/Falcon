// Entry point. Routing is deliberately tiny (ops-ui.md): every path under
// /ui serves this same shell via the server's SPA fallback, and the only
// path with special meaning today is /ui/auth/callback — the PKCE redirect
// target, a static route no axum handler parses (api/auth.md D5).
import { mount } from "svelte";

import App from "./App.svelte";
import { completeLogin, initAuth } from "./lib/auth";
import { loadConfig } from "./lib/config";

import "./app.css";

async function boot(): Promise<void> {
  const config = loadConfig();
  if (location.pathname === "/ui/auth/callback") {
    const relayedToParent = await completeLogin(config);
    if (relayedToParent) return; // silent-renew iframe: render nothing
  } else {
    await initAuth(config);
  }
  const target = document.getElementById("app");
  if (!target) throw new Error("missing #app mount point");
  mount(App, { target });
}

void boot();
