// The cameras and groups the caller may see, shared by every screen that
// names one, and kept current from the event stream.
import { derived, type Readable, writable } from "svelte/store";

import { all, api, describeError, ok, type Schemas } from "./api";
import { onEvent } from "./events";

export type Camera = Schemas["Camera"];
export type CameraGroup = Schemas["CameraGroup"];

const cameraStore = writable<Camera[] | null>(null);
const groupStore = writable<CameraGroup[]>([]);
const errorStore = writable<string | null>(null);

/** Null until they were first read. */
export const cameras: Readable<Camera[] | null> = { subscribe: cameraStore.subscribe };
export const cameraGroups: Readable<CameraGroup[]> = { subscribe: groupStore.subscribe };
/** Why they could not be read. */
export const camerasError: Readable<string | null> = { subscribe: errorStore.subscribe };

/** A camera's name by its id, or the start of the id of one since removed. */
export const cameraName: Readable<(id: string) => string> = derived(cameraStore, ($cameras) => {
  const names = new Map($cameras?.map((camera) => [camera.id, camera.name]));
  return (id: string) => names.get(id) ?? id.slice(0, 8);
});

export async function refreshCameras(): Promise<void> {
  try {
    const [cameraRows, groupRows] = await Promise.all([
      all((limit, offset) => ok(api.GET("/api/cameras", { params: { query: { limit, offset } } }))),
      ok(api.GET("/api/camera-groups")),
    ]);
    cameraStore.set(cameraRows);
    groupStore.set(groupRows);
    errorStore.set(null);
  } catch (e) {
    errorStore.set(describeError(e));
  }
}

/** Read them, and follow their states until the returned function is called. */
export function followCameras(): () => void {
  void refreshCameras();
  const stop = onEvent("camera_state", (change) => {
    let known = false;
    cameraStore.update((rows) => {
      if (rows === null) return rows;
      return rows.map((camera) => {
        if (camera.id !== change.camera_id) return camera;
        known = true;
        return { ...camera, state: change.state, state_detail: change.detail ?? null };
      });
    });
    // One added since, by this browser or another.
    if (!known) void refreshCameras();
  });
  return () => {
    stop();
    cameraStore.set(null);
    groupStore.set([]);
  };
}
