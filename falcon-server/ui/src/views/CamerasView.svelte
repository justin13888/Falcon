<script lang="ts">
  // Every camera and how it does, and the groups they are shown, granted and
  // alerted on by (adr/0049).
  import CameraPicker from "../components/CameraPicker.svelte";
  import CameraState from "../components/CameraState.svelte";
  import { api, ok, type Schemas } from "../lib/api";
  import { cameraGroups, cameraName, cameras, camerasError, refreshCameras } from "../lib/cameras";
  import { isAdmin } from "../lib/me";
  import { link } from "../lib/router";
  import { Task } from "../lib/task.svelte";

  const saving = new Task();
  /** The group in the form: `id` is null for a new one. */
  let editing = $state<{ id: string | null; name: string; cameraIds: string[] } | null>(null);

  async function saveGroup(event: SubmitEvent) {
    event.preventDefault();
    const group = editing;
    if (group === null) return;
    const body: Schemas["CameraGroupInput"] = { name: group.name, camera_ids: group.cameraIds };
    const saved = await saving.run(async () => {
      await (group.id === null
        ? ok(api.POST("/api/camera-groups", { body }))
        : ok(
            api.PUT("/api/camera-groups/{group_id}", {
              params: { path: { group_id: group.id } },
              body,
            }),
          ));
      await refreshCameras();
    });
    if (saved) editing = null;
  }

  async function removeGroup(group: Schemas["CameraGroup"]) {
    if (!confirm(`Delete the group "${group.name}"? Its cameras stay.`)) return;
    await saving.run(async () => {
      const path = { group_id: group.id };
      await ok(api.DELETE("/api/camera-groups/{group_id}", { params: { path } }));
      await refreshCameras();
    });
  }
</script>

<div class="page">
  <div class="row">
    <h1>Cameras</h1>
    {#if $isAdmin}
      <a class="button primary spread" href="/ui/cameras/new" onclick={link}>Add camera</a>
    {/if}
  </div>
  {#if $camerasError !== null}<p class="error" role="alert">{$camerasError}</p>{/if}
  {#if $cameras === null}
    {#if $camerasError === null}<p class="dim">Loading cameras…</p>{/if}
  {:else if $cameras.length === 0}
    <p class="dim">No cameras yet.</p>
  {:else}
    <ul class="plain lines panel">
      {#each $cameras as camera (camera.id)}
        <li>
          <a href={`/ui/cameras/${camera.id}`} onclick={link}>{camera.name}</a>
          <CameraState state={camera.state} />
          {#if camera.state !== "healthy" && camera.state_detail}
            <span class="dim">{camera.state_detail}</span>
          {/if}
          <span class="dim spread">{camera.url}</span>
        </li>
      {/each}
    </ul>
  {/if}

  <section class="panel stack">
    <h2>Groups</h2>
    {#if $cameraGroups.length === 0}<p class="dim">No groups.</p>{/if}
    <ul class="plain lines">
      {#each $cameraGroups as group (group.id)}
        <li>
          <strong>{group.name}</strong>
          <span class="dim">{group.camera_ids.map($cameraName).join(", ") || "no cameras"}</span>
          {#if $isAdmin}
            <span class="row spread">
              <button
                onclick={() =>
                  (editing = { id: group.id, name: group.name, cameraIds: group.camera_ids })}
                aria-label={`Edit the group ${group.name}`}
              >
                Edit
              </button>
              <button
                class="danger"
                disabled={saving.busy}
                onclick={() => void removeGroup(group)}
                aria-label={`Delete the group ${group.name}`}
              >
                Delete
              </button>
            </span>
          {/if}
        </li>
      {/each}
    </ul>
    {#if editing !== null}
      <form class="stack" onsubmit={saveGroup}>
        <h3>{editing.id === null ? "New group" : "Edit group"}</h3>
        <label class="field">Group name <input bind:value={editing.name} required /></label>
        <CameraPicker legend="Cameras" bind:cameraIds={editing.cameraIds} />
        <div class="row">
          <button class="primary" disabled={saving.busy}>Save group</button>
          <button type="button" onclick={() => (editing = null)}>Cancel</button>
        </div>
      </form>
    {:else if $isAdmin}
      <div>
        <button onclick={() => (editing = { id: null, name: "", cameraIds: [] })}>
          New group
        </button>
      </div>
    {/if}
    {#if saving.error !== null}<p class="error" role="alert">{saving.error}</p>{/if}
  </section>
</div>
