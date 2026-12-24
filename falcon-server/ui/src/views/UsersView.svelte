<script lang="ts">
  // Accounts, their roles and the cameras they are granted (adr/0039).
  import { onMount } from "svelte";

  import UserEditor from "../components/UserEditor.svelte";
  import { all, api, ok, type Schemas } from "../lib/api";
  import { me } from "../lib/me";
  import { Task } from "../lib/task.svelte";

  let users = $state<Schemas["Account"][] | null>(null);
  let editing = $state<Schemas["Account"] | null>(null);
  const empty = (): Schemas["CreateAccount"] => ({ username: "", password: "", role: "viewer" });
  let form = $state(empty());
  const task = new Task();

  async function read() {
    users = await all((limit, offset) =>
      ok(api.GET("/api/users", { params: { query: { limit, offset } } })),
    );
  }
  onMount(() => void task.run(read));

  async function create(event: SubmitEvent) {
    event.preventDefault();
    await task.run(async () => {
      const account = await ok(api.POST("/api/users", { body: form }));
      form = empty();
      await read();
      // What the account may see is chosen next.
      editing = account;
    });
  }
</script>

<div class="page">
  <h1>Users</h1>
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
  <section class="panel stack">
    <h2>Accounts</h2>
    <ul class="plain lines">
      {#each users ?? [] as user (user.id)}
        <li>
          <strong>{user.username}</strong>
          {#if user.display_name}<span>{user.display_name}</span>{/if}
          <span class="tag dim">{user.role}</span>
          {#if user.oidc_issuer}<span class="tag dim">identity provider</span>{/if}
          {#if user.disabled}<span class="tag bad">may not sign in</span>{/if}
          <span class="dim">
            {user.all_cameras || user.role === "admin" ? "every camera" : "chosen cameras"}
          </span>
          <button
            class="spread"
            aria-label={`Edit the user ${user.username}`}
            onclick={() => (editing = user)}
          >
            Edit
          </button>
        </li>
      {:else}
        <li class="dim">{task.busy ? "Loading…" : "No accounts."}</li>
      {/each}
    </ul>
    {#if editing !== null}
      {#key editing.id}
        <UserEditor
          account={editing}
          own={editing.id === $me?.id}
          onclose={(changed) => {
            editing = null;
            if (changed) void task.run(read);
          }}
        />
      {/key}
    {/if}
  </section>
  <form class="panel stack" onsubmit={create}>
    <h2>Add a user</h2>
    <div class="fields">
      <label class="field">
        User name
        <input autocapitalize="none" autocomplete="off" bind:value={form.username} required />
      </label>
      <label class="field">
        Password
        <input
          type="password"
          autocomplete="new-password"
          minlength="8"
          bind:value={form.password}
          required
        />
      </label>
      <label class="field">
        Role
        <select bind:value={form.role}>
          <option value="viewer">Viewer</option>
          <option value="operator">Operator</option>
          <option value="admin">Administrator</option>
        </select>
      </label>
    </div>
    <div><button class="primary" disabled={task.busy}>Add user</button></div>
  </form>
</div>
