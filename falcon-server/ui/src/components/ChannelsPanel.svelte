<script lang="ts">
  // Where the caller's notifications go while this app is closed.
  import { onMount } from "svelte";

  import { api, ok, type Schemas } from "../lib/api";
  import { isAdmin } from "../lib/me";
  import { type PushState, pushState, turnOffPush, turnOnPush } from "../lib/push";
  import { faultRule, tellsOfFaults } from "../lib/rules";
  import { Task } from "../lib/task.svelte";

  interface Props {
    /** The caller's rules, or null until they are read. */
    rules: Schemas["AlertRule"][] | null;
    /** A rule was added here. */
    onrule: () => Promise<void>;
  }
  const { rules, onrule }: Props = $props();

  let device = $state<PushState | null>(null);
  let channels = $state<Schemas["AlertChannel"][]>([]);
  let form = $state({ name: "", url: "" });
  let chosen = $state<Schemas["AlertChannelKind"] | null>(null);
  let secret = $state<{ name: string; value: string } | null>(null);
  let sent = $state(false);
  const task = new Task();

  const KINDS: Record<Schemas["AlertChannelKind"], string> = {
    webhook: "Webhook",
    unified_push: "UnifiedPush",
    web_push: "Browser",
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
    device = await pushState(channels);
  }
  onMount(() => void task.run(read));

  async function onDevice(change: () => Promise<void>) {
    await task.run(async () => {
      try {
        await change();
      } finally {
        await read();
      }
    });
  }

  async function addFaultRule() {
    await task.run(async () => {
      await ok(api.POST("/api/alerts/rules", { body: faultRule() }));
      await onrule();
    });
  }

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
  {#if device === "on"}
    <div class="row">
      <span class="ok">This device is alerted, also while the app is closed.</span>
      <button disabled={task.busy} onclick={() => void onDevice(turnOffPush)}>Turn off</button>
    </div>
  {:else if device === "off"}
    <div class="row">
      <button disabled={task.busy} onclick={() => void onDevice(turnOnPush)}>
        Alert this device
      </button>
      <span class="dim">Also while the app is closed.</span>
    </div>
  {:else if device === "install"}
    <p class="dim">
      To be alerted on this device, add the app to the Home Screen from the Share menu, and open it
      from there.
    </p>
  {:else if device === "denied"}
    <p class="dim">This browser blocks notifications for the app. Allow them in its settings.</p>
  {/if}
  {#if rules !== null && !tellsOfFaults(rules)}
    <div class="row">
      <button disabled={task.busy} onclick={() => void addFaultRule()}>
        Tell me when a camera or the storage fails
      </button>
      <span class="dim">No rule does.</span>
    </div>
  {/if}
  <p class="dim">Every notification is shown here, and also sent to each of these.</p>
  <ul class="plain lines">
    {#each channels as channel (channel.id)}
      <li>
        <strong>{channel.name}</strong>
        <span class="tag dim">{KINDS[channel.kind]}</span>
        <span class="dim">
          {channel.kind === "web_push" ? new URL(channel.url).hostname : channel.url}
        </span>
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
