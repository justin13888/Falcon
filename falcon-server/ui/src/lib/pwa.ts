// Installing the app and keeping it current (adr/0079). The service worker is
// built by vite.config.ts from pwa/sw.js.
import { type Readable, writable } from "svelte/store";

/** Chromium's offer to install, which the page may show when it likes. */
interface InstallPrompt extends Event {
  prompt(): Promise<unknown>;
}

const offer = writable<InstallPrompt | null>(null);
/** Null while the browser does not offer to install the app. */
export const installOffer: Readable<InstallPrompt | null> = { subscribe: offer.subscribe };

export function setUpPwa(): void {
  window.addEventListener("beforeinstallprompt", (event) => {
    event.preventDefault();
    offer.set(event as InstallPrompt);
  });
  window.addEventListener("appinstalled", () => offer.set(null));
  // Absent on plain HTTP, where the app runs as any page does.
  if (import.meta.env.PROD && "serviceWorker" in navigator) {
    navigator.serviceWorker.register("/ui/sw.js", { scope: "/ui" }).catch((e: unknown) => {
      console.warn("the app will not open offline:", e);
    });
  }
}

/** Ask to install. An offer can be used once. */
export async function install(prompt: InstallPrompt): Promise<void> {
  offer.set(null);
  await prompt.prompt();
}
