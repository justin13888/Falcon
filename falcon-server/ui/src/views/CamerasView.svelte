<script lang="ts">
  // Camera administration (ops-ui.md "Camera administration", S73): add,
  // edit, and remove cameras through the existing GraphQL mutations — no new
  // API surface. Changes take effect live via the runtime camera lifecycle
  // (server/wiring.md); no restart, no note needed. Mutation errors surface
  // by `code` (NOT_FOUND, BAD_REQUEST) rather than a generic toast. The
  // forms render only for admins — the UI hides what the server would
  // refuse, and the server still refuses it.
  import { onMount } from "svelte";

  import { describeError, gql } from "../lib/graphql";
  import { isAdmin } from "../lib/me";
  import { link } from "../lib/router";

  interface AdminCamera {
    id: string;
    name: string;
    url: string;
    transport: string;
    state: string;
    stateDetail: string | null;
    ptzSupported: boolean;
    zonesSource: "CONFIG" | "MUTATION";
  }

  const CAMERA_FIELDS = "id name url transport state stateDetail ptzSupported zonesSource";

  let cameras = $state<AdminCamera[] | null>(null);
  let error = $state<string | null>(null);

  // Add form.
  let addName = $state("");
  let addUrl = $state("");
  let addTransport = $state("tcp");
  let addError = $state<string | null>(null);
  let adding = $state(false);

  // Discovery: find ONVIF devices on the network and pre-fill the add form.
  interface Discovered {
    address: string;
    deviceUrl: string | null;
    endpointReference: string | null;
  }
  let discovered = $state<Discovered[] | null>(null);
  let discovering = $state(false);
  let discoverError = $state<string | null>(null);

  async function discover() {
    discovering = true;
    discoverError = null;
    try {
      const data = await gql<{ discoverCameras: Discovered[] }>(
        "{ discoverCameras { address deviceUrl endpointReference } }",
      );
      discovered = data.discoverCameras;
    } catch (e) {
      discovered = null;
      discoverError = describeError(e);
    } finally {
      discovering = false;
    }
  }

  /**
   * Seed the add form from a discovered device. Only the host is known --
   * the stream path needs ONVIF credentials the API deliberately cannot
   * hold -- so the URL is a starting point the operator completes, and the
   * form makes that obvious rather than pretending it is ready.
   */
  function useDiscovered(d: Discovered) {
    const host = d.address.split(":")[0] ?? d.address;
    addName = addName === "" ? host : addName;
    addUrl = `rtsp://${host}:554/`;
    addError = null;
  }

  // Inline edit.
  let editId = $state<string | null>(null);
  let editName = $state("");
  let editUrl = $state("");
  let editError = $state<string | null>(null);
  let busy = $state(false);

  async function load() {
    try {
      const data = await gql<{ cameras: AdminCamera[] }>(
        `{ cameras(limit: 500) { ${CAMERA_FIELDS} } }`,
      );
      cameras = data.cameras;
      error = null;
    } catch (e) {
      error = describeError(e);
    }
  }

  onMount(() => void load());

  async function add(e: SubmitEvent) {
    e.preventDefault();
    addError = null;
    adding = true;
    try {
      await gql<{ addCamera: { id: string } }>(
        `mutation ($input: AddCameraInput!) { addCamera(input: $input) { id } }`,
        { input: { name: addName, url: addUrl, transport: addTransport } },
      );
      addName = "";
      addUrl = "";
      await load();
    } catch (err) {
      addError = describeError(err);
    } finally {
      adding = false;
    }
  }

  function startEdit(camera: AdminCamera) {
    editId = camera.id;
    editName = camera.name;
    editUrl = camera.url;
    editError = null;
  }

  async function saveEdit(e: SubmitEvent) {
    e.preventDefault();
    if (editId === null) return;
    editError = null;
    busy = true;
    try {
      await gql<{ updateCamera: { id: string } }>(
        `mutation ($input: UpdateCameraInput!) { updateCamera(input: $input) { id } }`,
        { input: { id: editId, name: editName, url: editUrl } },
      );
      editId = null;
      await load();
    } catch (err) {
      editError = describeError(err);
    } finally {
      busy = false;
    }
  }

  async function remove(camera: AdminCamera) {
    if (!confirm(`Remove camera "${camera.name}"? Its chain stops; recorded footage stays until retention.`)) {
      return;
    }
    busy = true;
    try {
      await gql<{ removeCamera: boolean }>(`mutation ($id: ID!) { removeCamera(id: $id) }`, {
        id: camera.id,
      });
      await load();
    } catch (err) {
      error = describeError(err);
    } finally {
      busy = false;
    }
  }
</script>

<section>
  <h2>Cameras</h2>
  {#if error !== null}
    <p class="error">{error}</p>
  {/if}

  {#if cameras === null}
    <p class="dim">loading…</p>
  {:else}
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>name</th>
            <th>url</th>
            <th>transport</th>
            <th>state</th>
            <th>ptz</th>
            <th>zones</th>
            {#if $isAdmin}<th></th>{/if}
          </tr>
        </thead>
        <tbody>
          {#each cameras as camera (camera.id)}
            {#if editId === camera.id}
              <tr>
                <td colspan={$isAdmin ? 7 : 6}>
                  <form class="edit" onsubmit={saveEdit}>
                    <input type="text" bind:value={editName} aria-label="camera name" required />
                    <input type="text" bind:value={editUrl} aria-label="camera url" required />
                    <button type="submit" disabled={busy}>save</button>
                    <button type="button" onclick={() => (editId = null)} disabled={busy}>cancel</button>
                    {#if editError !== null}<span class="error">{editError}</span>{/if}
                  </form>
                </td>
              </tr>
            {:else}
              <tr>
                <td><a href={`/ui/cameras/${camera.id}`} onclick={link}>{camera.name}</a></td>
                <td class="url dim">{camera.url}</td>
                <td>{camera.transport}</td>
                <td>
                  <span class="state {camera.state.toLowerCase()}" title={camera.stateDetail ?? ""}>
                    {camera.state.toLowerCase()}
                  </span>
                </td>
                <td>{camera.ptzSupported ? "yes" : "—"}</td>
                <td class="dim">{camera.zonesSource === "MUTATION" ? "override" : "config"}</td>
                {#if $isAdmin}
                  <td class="actions">
                    <button onclick={() => startEdit(camera)} disabled={busy}>edit</button>
                    <button onclick={() => void remove(camera)} disabled={busy}>remove</button>
                  </td>
                {/if}
              </tr>
            {/if}
          {/each}
          {#if cameras.length === 0}
            <tr><td colspan={$isAdmin ? 7 : 6} class="dim">no cameras configured</td></tr>
          {/if}
        </tbody>
      </table>
    </div>
  {/if}

  {#if $isAdmin}
    <div class="discover">
      <h3>Find cameras</h3>
      <button type="button" onclick={() => void discover()} disabled={discovering}>
        {discovering ? "probing…" : "probe the network"}
      </button>
      <p class="dim note">
        A WS-Discovery multicast probe. It does not cross subnets or VLANs, and the API cannot
        resolve stream URLs — that needs ONVIF credentials it has no safe place to keep. Run
        <code>falcon discover --toml</code> on the host for full config blocks with resolved
        RTSP URLs.
      </p>
      {#if discoverError !== null}
        <p class="error">{discoverError}</p>
      {:else if discovered !== null}
        {#if discovered.length === 0}
          <p class="dim">no devices answered</p>
        {:else}
          <ul class="found">
            {#each discovered as device (device.address)}
              <li>
                <span class="name">{device.address}</span>
                {#if device.deviceUrl}<span class="dim">{device.deviceUrl}</span>{/if}
                <button type="button" onclick={() => useDiscovered(device)}>use</button>
              </li>
            {/each}
          </ul>
        {/if}
      {/if}
    </div>

    <form class="add" onsubmit={add}>
      <h3>Add camera</h3>
      <label>name <input type="text" bind:value={addName} required /></label>
      <label>url <input type="text" bind:value={addUrl} placeholder="rtsp://…" required /></label>
      <label>
        transport
        <select bind:value={addTransport}>
          <option value="tcp">tcp</option>
          <option value="udp">udp</option>
        </select>
      </label>
      <button type="submit" disabled={adding}>add</button>
      {#if addError !== null}<span class="error">{addError}</span>{/if}
      <p class="dim note">a camera added here starts recording live — no restart needed</p>
    </form>
  {/if}
</section>

<style>
  .table-wrap {
    overflow-x: auto;
  }
  table {
    border-collapse: collapse;
    min-width: 44rem;
  }
  th {
    text-align: left;
    color: var(--dim);
    font-weight: normal;
    padding: 0.25rem 0.75rem 0.25rem 0;
  }
  td {
    padding: 0.3rem 0.75rem 0.3rem 0;
    border-top: 1px solid #232b34;
  }
  td a {
    color: var(--text);
    font-weight: 600;
    text-decoration: none;
  }
  td a:hover {
    color: var(--accent);
  }
  .url {
    max-width: 22rem;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .state.healthy {
    color: var(--ok);
  }
  .state.connecting,
  .state.degraded {
    color: var(--warn);
  }
  .state.unhealthy,
  .state.disabled {
    color: var(--bad);
  }
  .actions {
    display: flex;
    gap: 0.3rem;
  }
  .discover {
    margin-top: 1rem;
    max-width: 48rem;
  }
  .discover h3,
  form.add h3 {
    margin: 0 0 0.5rem;
    font-size: 0.95rem;
  }
  .found {
    list-style: none;
    margin: 0.5rem 0 0;
    padding: 0;
    display: grid;
    gap: 0.35rem;
  }
  .found li {
    display: flex;
    align-items: baseline;
    gap: 0.6rem;
  }
  form.add {
    margin-top: 1.25rem;
    display: flex;
    gap: 0.6rem;
    align-items: center;
    flex-wrap: wrap;
  }
  form.add h3 {
    margin: 0;
    font-size: 0.95rem;
    width: 100%;
  }
  form.edit {
    display: flex;
    gap: 0.5rem;
    align-items: center;
    flex-wrap: wrap;
  }
  label {
    display: flex;
    gap: 0.3rem;
    align-items: center;
    color: var(--dim);
  }
  input,
  select {
    background: var(--panel);
    color: var(--text);
    border: 1px solid var(--dim);
    border-radius: 4px;
    padding: 0.2rem 0.4rem;
    font: inherit;
  }
  button {
    background: none;
    border: 1px solid var(--accent);
    color: var(--accent);
    border-radius: 4px;
    padding: 0.2rem 0.7rem;
    font: inherit;
    cursor: pointer;
  }
  button:hover:enabled {
    background: var(--accent);
    color: var(--bg);
  }
  button:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .note {
    width: 100%;
    margin: 0;
  }
</style>
