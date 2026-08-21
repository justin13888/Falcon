// Current-user store: `{ me { roles } }` drives admin gating in the UI —
// the UI hides what the server would refuse, and the server still refuses it
// (ops-ui.md "Camera administration"). Under dev-noauth the server injects a
// dev admin, so the same query works in both modes.

import { derived, writable, type Readable } from "svelte/store";

import { gql } from "./graphql";

export interface Me {
  sub: string;
  email: string | null;
  name: string | null;
  roles: string[];
}

const store = writable<Me | null>(null);

/** The authenticated user, or null (anonymous / query failed). */
export const me: Readable<Me | null> = { subscribe: store.subscribe };

/** Whether the current user may use the admin-gated forms and controls. */
export const isAdmin: Readable<boolean> = derived(
  me,
  ($me) => $me?.roles.includes("admin") ?? false,
);

/** Refresh `me` once the auth store settles (App.svelte calls this). */
export async function refreshMe(): Promise<void> {
  try {
    const data = await gql<{ me: Me | null }>("{ me { sub email name roles } }");
    store.set(data.me);
  } catch {
    store.set(null);
  }
}
