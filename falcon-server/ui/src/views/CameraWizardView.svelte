<script lang="ts">
  // Adding a camera: find it on the network or type its address, run it
  // through the doctor (adr/0078), then store it. A camera that failed can
  // still be added, as it may only be switched off.
  import CheckReport from "../components/CheckReport.svelte";
  import { api, ok, type Schemas } from "../lib/api";
  import { hostOf, scopeName, splitCredentials } from "../lib/camera-form";
  import { refreshCameras } from "../lib/cameras";
  import { isAdmin } from "../lib/me";
  import { navigate } from "../lib/router";
  import { Task } from "../lib/task.svelte";

  const discovering = new Task();
  const checking = new Task();
  const adding = new Task();

  let found = $state<Schemas["DiscoveredCamera"][] | null>(null);
  let name = $state("");
  let url = $state("");
  let substreamUrl = $state("");
  let onvifUrl = $state("");
  let transport = $state("tcp");
  let username = $state("");
  let password = $state("");

  /** The last check, and the form it was of. */
  let checked = $state<{ check: Schemas["CameraCheck"]; form: string } | null>(null);
  const form = $derived(
    JSON.stringify([url, substreamUrl, onvifUrl, transport, username, password]),
  );
  /** Null once the form no longer says what was checked. */
  const check = $derived(checked?.form === form ? checked.check : null);
  const credentials = $derived(username === "" ? null : { username, password });

  function discover() {
    return discovering.run(async () => {
      found = await ok(api.POST("/api/discovery"));
    });
  }

  function choose(device: Schemas["DiscoveredCamera"]) {
    url = `rtsp://${hostOf(device.address)}:554/`;
    onvifUrl = device.device_url ?? "";
    name ||= scopeName(device.scopes) ?? "";
    document.getElementById("camera-url")?.focus();
  }

  function takeCredentials(text: string): string {
    const split = splitCredentials(text);
    if (split === null) return text.trim();
    ({ username, password } = split);
    return split.url;
  }

  async function runCheck(event: SubmitEvent) {
    event.preventDefault();
    url = takeCredentials(url);
    substreamUrl = takeCredentials(substreamUrl);
    const of = form;
    await checking.run(async () => {
      const body: Schemas["CheckCamera"] = {
        url,
        substream_url: substreamUrl || null,
        onvif_url: onvifUrl || null,
        transport,
        credentials,
      };
      checked = { check: await ok(api.POST("/api/camera-checks", { body })), form: of };
    });
  }

  function add() {
    return adding.run(async () => {
      const body: Schemas["AddCamera"] = {
        name,
        url,
        transport,
        credentials,
        settings: {
          ...(substreamUrl ? { substream_url: substreamUrl } : {}),
          ...(onvifUrl ? { onvif_url: onvifUrl } : {}),
        },
      };
      const camera = await ok(api.POST("/api/cameras", { body }));
      await refreshCameras();
      navigate(`/ui/cameras/${camera.id}`);
    });
  }
</script>

<div class="page">
  <h1>Add a camera</h1>
  {#if !$isAdmin}
    <p class="dim">Only an administrator can add cameras.</p>
  {:else}
    <section class="panel stack">
      <h2>1. Find it</h2>
      <div class="row">
        <button onclick={() => void discover()} disabled={discovering.busy}>
          {discovering.busy ? "Searching…" : "Search the network"}
        </button>
        <span class="dim">or type its address below</span>
      </div>
      {#if discovering.error !== null}<p class="error" role="alert">{discovering.error}</p>{/if}
      {#if found !== null}
        <p role="status" class="dim">
          {found.length === 0
            ? "No ONVIF camera answered. It may have ONVIF turned off, or be on another network."
            : `${found.length} found`}
        </p>
        <ul class="plain lines">
          {#each found as device (device.endpoint_reference ?? device.address)}
            <li>
              <strong>{scopeName(device.scopes) ?? "Unnamed device"}</strong>
              <span class="dim">{hostOf(device.address)}</span>
              <button
                class="spread"
                onclick={() => choose(device)}
                aria-label={`Use the camera at ${hostOf(device.address)}`}
              >
                Use
              </button>
            </li>
          {/each}
        </ul>
      {/if}
    </section>

    <form class="panel stack" onsubmit={runCheck}>
      <h2>2. Connect to it</h2>
      <div class="fields">
        <label class="field">Name <input bind:value={name} required /></label>
        <label class="field">
          RTSP URL
          <input
            id="camera-url"
            type="url"
            placeholder="rtsp://192.168.1.20:554/stream1"
            pattern="\s*[rR][tT][sS][pP]://.+"
            title="An rtsp:// address"
            autocapitalize="none"
            bind:value={url}
            required
          />
        </label>
        <label class="field">
          Substream URL (optional)
          <input type="url" autocapitalize="none" bind:value={substreamUrl} />
        </label>
        <label class="field">
          ONVIF URL (optional)
          <input type="url" autocapitalize="none" bind:value={onvifUrl} />
        </label>
        <label class="field">
          User name
          <input autocapitalize="none" autocomplete="off" bind:value={username} />
        </label>
        <label class="field">
          Password
          <input type="password" autocomplete="off" bind:value={password} />
        </label>
        <label class="field">
          Transport
          <select bind:value={transport}>
            <option value="tcp">TCP</option>
            <option value="udp">UDP</option>
          </select>
        </label>
      </div>
      <p class="dim">
        The substream is a smaller picture of the same scene: the live grid shows it and motion and
        objects are found in it.
      </p>
      <div class="row">
        <button class="primary" disabled={checking.busy}>
          {checking.busy ? "Checking…" : "Check camera"}
        </button>
        {#if checking.busy}
          <span class="dim" role="status">Recording and analysing it for up to 90 seconds.</span>
        {/if}
      </div>
      {#if checking.error !== null}<p class="error" role="alert">{checking.error}</p>{/if}
    </form>

    {#if check !== null}
      <section class="panel stack">
        <h2>3. Add it</h2>
        <CheckReport {check} />
        <div>
          <button
            class={check.verdict === "fail" ? "" : "primary"}
            disabled={adding.busy || name.trim() === ""}
            onclick={() => void add()}
          >
            {check.verdict === "fail" ? "Add it anyway" : "Add camera"}
          </button>
        </div>
        {#if adding.error !== null}<p class="error" role="alert">{adding.error}</p>{/if}
      </section>
    {/if}
  {/if}
</div>
