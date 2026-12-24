// The notification centre: the caller's alert notifications, those the event
// stream brings added as they are raised, and which are new since the centre
// was last opened in this browser.
import { derived, type Readable, writable } from "svelte/store";

import { api, ok, type Schemas } from "./api";
import { onEvent } from "./events";

export type Notification = Schemas["AlertNotification"];

const KEPT = 200;
const SEEN_KEY = "falcon.notifications.seen";
/** How long a notification stays on screen by itself. */
const TOAST_MS = 8_000;

const store = writable<Notification[]>([]);
const seen = writable<string>("");
const toastStore = writable<Notification[]>([]);

/** Newest first. */
export const notifications: Readable<Notification[]> = { subscribe: store.subscribe };
/** Those raised in the last few seconds. */
export const toasts: Readable<Notification[]> = { subscribe: toastStore.subscribe };

export const unread: Readable<number> = derived(
  [store, seen],
  ([$notifications, $seen]) => $notifications.filter((n) => n.created_at > $seen).length,
);

/** `added` and `known` as one list, newest first, each notification once. */
export function merge(known: Notification[], added: Notification[]): Notification[] {
  const byId = new Map([...known, ...added].map((n) => [n.id, n]));
  return [...byId.values()]
    .sort((a, b) => Date.parse(b.created_at) - Date.parse(a.created_at))
    .slice(0, KEPT);
}

function stored(key: string): string {
  try {
    return localStorage.getItem(key) ?? "";
  } catch {
    // Storage can be turned off; everything is then new after a reload.
    return "";
  }
}

let seenKey = SEEN_KEY;

/** Everything listed now has been seen. */
export function markSeen(): void {
  let newest = "";
  store.subscribe((rows) => (newest = rows[0]?.created_at ?? ""))();
  if (newest === "") return;
  seen.set(newest);
  try {
    localStorage.setItem(seenKey, newest);
  } catch {
    // As above.
  }
}

export function dismiss(id: string): void {
  toastStore.update((rows) => rows.filter((n) => n.id !== id));
}

export async function refreshNotifications(): Promise<void> {
  const rows = await ok(
    api.GET("/api/alerts/notifications", { params: { query: { limit: KEPT } } }),
  );
  store.update((known) => merge(known, rows));
}

/** Follow `user`'s notifications until the returned function is called. */
export function followNotifications(user: string): () => void {
  seenKey = `${SEEN_KEY}.${user}`;
  seen.set(stored(seenKey));
  // The stream still brings new ones when the first read fails, and the
  // centre reads them again when it is opened.
  refreshNotifications().catch(() => {});
  const stop = onEvent("alert", (alert) => {
    store.update((known) => merge(known, [alert]));
    if (alert.quiet) return;
    toastStore.update((rows) => [alert, ...rows.filter((n) => n.id !== alert.id)].slice(0, 3));
    setTimeout(() => dismiss(alert.id), TOAST_MS);
  });
  return () => {
    stop();
    store.set([]);
    toastStore.set([]);
  };
}

/** Where a notification leads: the footage it is about, else the centre. */
export function notificationHref(n: Notification): string {
  if (!n.camera_id) return "/ui/notifications";
  return `/ui/playback/${n.camera_id}?at=${encodeURIComponent(n.created_at)}`;
}
