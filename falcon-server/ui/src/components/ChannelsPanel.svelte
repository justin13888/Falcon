<script lang="ts">
  // Where the caller's notifications go besides this app.
  import { onMount } from "svelte";

  import { api, ok, type Schemas } from "../lib/api";
  import { isAdmin } from "../lib/me";
  import { Task } from "../lib/task.svelte";

  let channels = $state<Schemas["AlertChannel"][]>([]);
  let form = $state({ name: "", url: "" });
  let chosen = $state<Schemas["AlertChannelKind"] | null>(null);
  let secret = $state<{ name: string; value: string } | null>(null);
  let sent = $state(false);
  const task = new Task();

  const KINDS: Record<Schemas["AlertChannelKind"], string> = {
    webhook: "Webhook",
    unified_push: "UnifiedPush",
  };
  // Only an administrator may have the server send to an address of their choice.
  const offered = $derived<Schemas["AlertChannelKind"][]>(
    $isAdmin ? ["webhook", "unified_push"] : ["unified_push"],
  );
  const kind = $derived(
    chosen !== null && offered.includes(chosen) ? chosen : (offered[0] ?? "unified_push"),
  );

  async function read() {
    channels = await ok(api.GET("/api/alerts/channels"));
  }
  onMount(() => void task.run(read));

  async function add(event: SubmitEvent) {
    event.preventDefault();
    await task.run(async () => {
      const created = await ok(api.POST("/api/alerts/channels", { body: { ...form, kind } }));
      secret = created.secret ? { name: created.channel.name, value: created.secret } : null;
      form = { name: "", url: "" };
      chosen = null;
      await read();
    });
  }

  async function remove(channel: Schemas["AlertChannel"]) {
    if (!confirm(`Delete the channel "${channel.name}"?`)) return;
    await task.run(async () => {
      const path = { channel_id: channel.id };
      await ok(api.DELETE("/api/alerts/channels/{channel_id}", { params: { path } }));
      await read();
    });
  }

  async function test() {
    sent = await task.run(() => ok(api.POST("/api/alerts/test")));
  }
</script>

<section class="panel stack">
  <h2>Channels</h2>
  <p class="dim">Every notification is shown here, and also sent to each of these.</p>
  <ul class="plain lines">
    {#each channels as channel (channel.id)}
      <li>
        <strong>{channel.name}</strong>
        <span class="tag dim">{KINDS[channel.kind]}</span>
        <span class="dim">{channel.url}</span>
        <button
          class="danger spread"
          disabled={task.busy}
          aria-label={`Delete the channel ${channel.name}`}
          onclick={() => void remove(channel)}
        >
          Delete
        </button>
      </li>
    {:else}
      <li class="dim">No channels.</li>
    {/each}
  </ul>
  {#if secret !== null}
    <p role="status" class="warn">
      The secret that signs what is sent to "{secret.name}", shown only now:
      <code>{secret.value}</code>
    </p>
  {/if}
  <form class="fields" onsubmit={add}>
    <label class="field">Channel name <input bind:value={form.name} required /></label>
    <label class="field">
      Kind
      <select bind:value={() => kind, (value) => (chosen = value)}>
        {#each offered as value (value)}
          <option {value}>{KINDS[value]}</option>
        {/each}
      </select>
    </label>
    <label class="field">URL <input type="url" bind:value={form.url} required /></label>
    <div class="row">
      <button disabled={task.busy}>Add channel</button>
    </div>
  </form>
  <div class="row">
    <button disabled={task.busy} onclick={() => void test()}>Send a test notification</button>
    {#if sent}<span class="ok" role="status">Sent.</span>{/if}
  </div>
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
</section>
