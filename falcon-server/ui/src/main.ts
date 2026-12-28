// Entry point. Every path under /ui serves this same shell via the server's
// SPA fallback; client-side routing lives in lib/router.ts.
import { mount } from "svelte";

import App from "./App.svelte";
import { initAuth, takeSignInError } from "./lib/auth";
import { loadConfig } from "./lib/config";
import { setUpPwa } from "./lib/pwa";

import "./app.css";

async function boot(): Promise<void> {
  await initAuth(loadConfig(), takeSignInError());
  setUpPwa();
  const target = document.getElementById("app");
  if (!target) throw new Error("missing #app mount point");
  mount(App, { target });
}

void boot();
