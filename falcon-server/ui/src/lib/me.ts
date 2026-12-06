// Current-user store: `GET /api/me` drives admin gating in the UI — the UI
// hides what the server would refuse, and the server still refuses it
// (ops-ui.md "Camera administration"). Under dev-noauth the server injects a
// development admin, so the same request works in both modes.

import { derived, writable, type Readable } from "svelte/store";

import { apiFetch, onUnauthorized } from "./auth";

/** The caller as `GET /api/me` describes it (falcon-api `Me`). */
export interface Me {
  /** Absent for the development principal. */
  id: string | null;
  username: string;
  role: "viewer" | "operator" | "admin";
  /** What this credential may do. */
  permissions: ("view" | "operate" | "admin")[];
  all_cameras: boolean;
  cameras: string[];
  credential: "session" | "api_token" | "oidc" | "development";
}

const store = writable<Me | null>(null);

/** The authenticated user, or null (anonymous / request failed). */
export const me: Readable<Me | null> = { subscribe: store.subscribe };

/**
 * Whether the current user may use the admin-gated forms and controls: the
 * credential's own permissions, so a narrowed token is not shown controls
 * the server would refuse.
 */
export const isAdmin: Readable<boolean> = derived(
  me,
  ($me) => $me?.permissions.includes("admin") ?? false,
);

/** Refresh `me` once the auth store settles (App.svelte calls this). */
export async function refreshMe(): Promise<void> {
  try {
    const resp = await apiFetch("GET", "/api/me");
    if (resp.status === 401) {
      store.set(null);
      onUnauthorized();
      return;
    }
    store.set(resp.ok ? ((await resp.json()) as Me) : null);
  } catch {
    store.set(null);
  }
}

/** Forget the user on sign-out, so admin controls never outlive the session. */
export function clearMe(): void {
  store.set(null);
}
