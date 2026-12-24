// Hand-rolled history-API router (ops-ui.md "Serving"): every client route
// lives under /ui and resolves on hard reload through the server's SPA
// fallback, so all this module does is map pathnames to views and push
// history entries. No dependency: the route table is short.

import { writable, type Readable } from "svelte/store";

export type Route =
  | { view: "dashboard" }
  | { view: "playback"; cameraId: string; atMs: number | null }
  | { view: "cameras" }
  | { view: "camera-new" }
  | { view: "camera"; cameraId: string }
  | { view: "camera-settings"; cameraId: string }
  | { view: "camera-zones"; cameraId: string }
  | { view: PageView };

/** The views that are one path segment and take nothing from it. */
const PAGES = [
  "review",
  "search",
  "exports",
  "alerts",
  "notifications",
  "faces",
  "users",
  "system",
  "settings",
  "account",
] as const;
export type PageView = (typeof PAGES)[number];

/**
 * Map a pathname under /ui to a view. Unknown paths fall back to the
 * dashboard — the SPA fallback already served the shell for them, and a
 * blank page helps nobody (ops-ui.md).
 */
export function matchRoute(url: string): Route {
  // Accept a full path with query string: whatever names a moment links to
  // /ui/playback/{id}?at=<ISO instant>, which opens the timeline there.
  const [pathname = "", query = ""] = url.split("?", 2);
  const rest = pathname.replace(/^\/ui\/?/, "").replace(/\/+$/, "");
  const [head, id, tab, ...more] = rest.split("/");
  if (more.length > 0) return { view: "dashboard" };
  if (head === "playback" && id && tab === undefined) {
    return { view: "playback", cameraId: id, atMs: parseAt(query) };
  }
  if (head === "cameras") {
    if (id === undefined) return { view: "cameras" };
    if (tab === "settings") return { view: "camera-settings", cameraId: id };
    if (tab === "zones") return { view: "camera-zones", cameraId: id };
    if (tab !== undefined) return { view: "dashboard" };
    return id === "new" ? { view: "camera-new" } : { view: "camera", cameraId: id };
  }
  const page = PAGES.find((name) => name === head);
  return page !== undefined && id === undefined ? { view: page } : { view: "dashboard" };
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
