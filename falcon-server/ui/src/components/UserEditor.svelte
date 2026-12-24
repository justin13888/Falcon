<script lang="ts">
  // One account: its role, what it may see, its password and its sessions.
  import { onMount, untrack } from "svelte";

  import { api, ok, type Schemas } from "../lib/api";
  import { Task } from "../lib/task.svelte";
  import CameraPicker from "./CameraPicker.svelte";

  let {
    account,
    own,
    onclose,
  }: {
    account: Schemas["Account"];
    /** Whether it is the caller's, which it must not lock out of here. */
    own: boolean;
    onclose: (changed: boolean) => void;
  } = $props();

  const form = $state(
    untrack(() => ({
      display_name: account.display_name ?? "",
      role: account.role,
      all_cameras: account.all_cameras,
      disabled: account.disabled,
      password: "",
    })),
  );
  let cameraIds = $state<string[]>([]);
  let groupIds = $state<string[]>([]);
  /** Whether they were read: saved before that, they would be taken away. */
  let granted = $state(false);
  let signedOut = $state(false);
  const task = new Task();
  const params = $derived({ params: { path: { user_id: account.id } } });

  const readGrants = () =>
    task.run(async () => {
      const [cameras, groups] = await Promise.all([
        ok(api.GET("/api/users/{user_id}/cameras", params)),
        ok(api.GET("/api/users/{user_id}/camera-groups", params)),
      ]);
      cameraIds = cameras.camera_ids;
      groupIds = groups.group_ids;
      granted = true;
    });
  onMount(() => void readGrants());

  async function save(event: SubmitEvent) {
    event.preventDefault();
    const saved = await task.run(async () => {
      const { password, ...fields } = form;
      const body = password === "" ? fields : { ...fields, password };
      await ok(api.PATCH("/api/users/{user_id}", { ...params, body }));
      await ok(
        api.PUT("/api/users/{user_id}/cameras", { ...params, body: { camera_ids: cameraIds } }),
      );
      await ok(
        api.PUT("/api/users/{user_id}/camera-groups", { ...params, body: { group_ids: groupIds } }),
      );
    });
    if (saved) onclose(true);
  }

  async function signOut() {
    signedOut = await task.run(() => ok(api.DELETE("/api/users/{user_id}/sessions", params)));
  }

  async function remove() {
    if (!confirm(`Delete the account "${account.username}"?`)) return;
    if (await task.run(() => ok(api.DELETE("/api/users/{user_id}", params)))) onclose(true);
  }
</script>

<form class="stack" onsubmit={save}>
  <h3>Edit {account.username}</h3>
  <div class="fields">
    <label class="field">Display name <input bind:value={form.display_name} /></label>
    <label class="field">
      Role
      <select bind:value={form.role} disabled={own}>
        <option value="viewer">Viewer: watch and review</option>
        <option value="operator">Operator: also acknowledge and arm</option>
        <option value="admin">Administrator</option>
      </select>
    </label>
    <label class="field">
      New password
      <input
        type="password"
        autocomplete="new-password"
        minlength="8"
        placeholder="unchanged"
        bind:value={form.password}
      />
    </label>
  </div>
  <div class="row">
    <label class="check">
      <input type="checkbox" bind:checked={form.all_cameras} /> May see every camera
    </label>
    <label class="check">
      <input type="checkbox" bind:checked={form.disabled} disabled={own} /> May not sign in
    </label>
  </div>
  {#if granted && !form.all_cameras && form.role !== "admin"}
    <CameraPicker legend="May see" bind:cameraIds bind:groupIds />
  {/if}
  <div class="row">
    <button class="primary" disabled={task.busy || !granted}>Save user</button>
    <button type="button" onclick={() => onclose(false)}>Cancel</button>
    <button type="button" disabled={task.busy} onclick={() => void signOut()}>
      Sign out everywhere
    </button>
    {#if !own}
      <button type="button" class="danger" disabled={task.busy} onclick={() => void remove()}>
        Delete user
      </button>
    {/if}
    {#if signedOut}<span class="ok" role="status">Signed out.</span>{/if}
  </div>
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
  {#if !granted && !task.busy}
    <p class="warn">
      What this user may see could not be read.
      <button type="button" onclick={() => void readGrants()}>Try again</button>
    </p>
  {/if}
</form>
