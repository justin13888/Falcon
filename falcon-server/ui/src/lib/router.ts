// Hand-rolled history-API router (ops-ui.md "Serving"): every client route
// lives under /ui and resolves on hard reload through the server's SPA
// fallback, so all this module does is map pathnames to views and push
// history entries. No dependency — the route table is five entries.

import { writable, type Readable } from "svelte/store";

export type Route =
  | { view: "dashboard" }
  | { view: "playback"; cameraId: string; atMs: number | null }
  | { view: "cameras" }
  | { view: "camera"; cameraId: string }
  | { view: "faces" };

/**
 * Map a pathname under /ui to a view. Unknown paths fall back to the
 * dashboard — the SPA fallback already served the shell for them, and a
 * blank page helps nobody (ops-ui.md).
 */
export function matchRoute(url: string): Route {
  // Accept a full path with query string: the event feeds link to
  // /ui/playback/{id}?at=<ISO instant> so a detection or face match opens
  // the timeline already positioned at the moment it happened.
  const [pathname = "", query = ""] = url.split("?", 2);
  const rest = pathname.replace(/^\/ui\/?/, "").replace(/\/+$/, "");
  const parts = rest === "" ? [] : rest.split("/");
  const head = parts[0];
  if (head === undefined) return { view: "dashboard" };
  if (head === "playback" && parts.length === 2 && parts[1]) {
    return { view: "playback", cameraId: parts[1], atMs: parseAt(query) };
  }
  if (head === "cameras") {
    if (parts.length === 2 && parts[1]) return { view: "camera", cameraId: parts[1] };
    if (parts.length === 1) return { view: "cameras" };
  }
  if (head === "faces" && parts.length === 1) return { view: "faces" };
  return { view: "dashboard" };
}

/**
 * `at` as epoch milliseconds, or null when absent or unparseable. An
 * unparseable instant is not an error: the timeline falls back to its
 * default window, which is strictly better than refusing to open.
 */
function parseAt(query: string): number | null {
  const raw = new URLSearchParams(query).get("at");
  if (raw === null) return null;
  const ms = Date.parse(raw);
  return Number.isFinite(ms) ? ms : null;
}

const store = writable<Route>(
  typeof location !== "undefined"
    ? matchRoute(location.pathname + location.search)
    : { view: "dashboard" },
);

/** The current client-side route. */
export const route: Readable<Route> = { subscribe: store.subscribe };

/** Navigate to a path under /ui, pushing a history entry. */
export function navigate(path: string): void {
  history.pushState(null, "", path);
  store.set(matchRoute(path));
}

/**
 * Anchor click handler: left-clicks without modifiers route client-side;
 * everything else (new tab, copy link) keeps native anchor behavior — the
 * href is a real URL the SPA fallback serves.
 */
export function link(event: MouseEvent): void {
  if (event.defaultPrevented || event.button !== 0) return;
  if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  const anchor = (event.currentTarget ?? event.target) as HTMLAnchorElement | null;
  const href = anchor?.getAttribute("href");
  if (!href || !href.startsWith("/ui")) return;
  event.preventDefault();
  navigate(href);
}

if (typeof window !== "undefined") {
  window.addEventListener("popstate", () => {
    store.set(matchRoute(location.pathname + location.search));
  });
}
