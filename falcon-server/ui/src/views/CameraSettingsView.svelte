<script lang="ts">
  // How a camera is reached, analysed and recorded, and its removal.
  import { untrack } from "svelte";

  import RecordingForm from "../components/RecordingForm.svelte";
  import { api, ok, type Schemas } from "../lib/api";
  import { splitCredentials } from "../lib/camera-form";
  import { cameras, refreshCameras } from "../lib/cameras";
  import { link, navigate } from "../lib/router";
  import { Task } from "../lib/task.svelte";

  let { cameraId }: { cameraId: string } = $props();

  const camera = $derived($cameras?.find((c) => c.id === cameraId));
  const saving = new Task();
  const removing = new Task();
  let saved = $state(false);

  type Settings = Schemas["CameraSettings"];
  interface Form {
    name: string;
    url: string;
    transport: string;
    username: string;
    password: string;
    clearCredentials: boolean;
    settings: Settings & { substream_url: string; onvif_url: string };
  }
  let form = $state<Form | null>(null);

  function fill(c: Schemas["Camera"]): Form {
    return {
      name: c.name,
      url: c.url,
      transport: c.transport,
      username: "",
      password: "",
      clearCredentials: false,
      settings: {
        ...c.settings,
        substream_url: c.settings.substream_url ?? "",
        onvif_url: c.settings.onvif_url ?? "",
      },
    };
  }

  // Once: a state change must not undo what is being typed.
  $effect(() => {
    if (camera !== undefined && untrack(() => form) === null) form = fill(camera);
  });

  const NUMBERS: { key: keyof Settings; label: string; min: number; max: number; step: string }[] =
    [
      { key: "motion_sensitivity", label: "Motion sensitivity", min: 0.0001, max: 1, step: "any" },
      { key: "motion_luma_threshold", label: "Luma threshold", min: 1, max: 255, step: "1" },
      {
        key: "motion_cooldown_seconds",
        label: "Motion cooldown (s)",
        min: 0,
        max: 3600,
        step: "any",
      },
      {
        key: "onvif_motion_hold_seconds",
        label: "ONVIF motion hold (s)",
        min: 0,
        max: 3600,
        step: "any",
      },
      {
        key: "onvif_max_alarm_seconds",
        label: "Longest ONVIF alarm (s)",
        min: 0,
        max: 86400,
        step: "any",
      },
      {
        key: "segment_duration_seconds",
        label: "Segment length (s)",
        min: 1,
        max: 60,
        step: "any",
      },
      {
        key: "part_duration_seconds",
        label: "Low-latency part (s)",
        min: 0.1,
        max: 4,
        step: "any",
      },
    ];
  const SWITCHES: { key: keyof Settings; label: string }[] = [
    { key: "detection_enabled", label: "Object detection" },
    { key: "face_enabled", label: "Face recognition" },
    { key: "onvif_events", label: "ONVIF events" },
    { key: "llhls", label: "Low-latency live view" },
    { key: "talkback_enabled", label: "Talk-back (untested on real cameras)" },
  ];

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (form === null) return;
    const pasted = splitCredentials(form.url);
    if (pasted !== null) Object.assign(form, pasted);
    const { name, url, transport, username, password, clearCredentials, settings } = form;
    saved = await saving.run(async () => {
      const body: Schemas["UpdateCamera"] = {
        name,
        transport,
        settings: { ...settings },
        // The stored address may be shown with parts of it withheld.
        ...(url === camera?.url ? {} : { url }),
        ...(username === "" ? {} : { credentials: { username, password } }),
        ...(clearCredentials && username === "" ? { clear_credentials: true } : {}),
      };
      const path = { camera_id: cameraId };
      form = fill(await ok(api.PATCH("/api/cameras/{camera_id}", { params: { path }, body })));
      await refreshCameras();
    });
  }

  async function remove() {
    if (!confirm(`Remove ${camera?.name ?? "this camera"} and all of its footage?`)) return;
    await removing.run(async () => {
      const path = { camera_id: cameraId };
      await ok(api.DELETE("/api/cameras/{camera_id}", { params: { path } }));
      navigate("/ui/cameras");
      await refreshCameras();
    });
  }
</script>

<div class="page">
  <h1>Settings of {camera?.name ?? "a camera"}</h1>
  <p><a href={`/ui/cameras/${cameraId}`} onclick={link}>Back to the camera</a></p>
  {#if form === null}
    <p class="dim">{$cameras === null ? "Loading…" : "There is no such camera."}</p>
  {:else}
    <form class="panel stack" onsubmit={save} oninput={() => (saved = false)}>
      <h2>Camera</h2>
      <div class="fields">
        <label class="field">Name <input bind:value={form.name} required /></label>
        <label class="field">RTSP URL <input bind:value={form.url} required /></label>
        <label class="field">Substream URL <input bind:value={form.settings.substream_url} /></label>
        <label class="field">ONVIF URL <input bind:value={form.settings.onvif_url} /></label>
        <label class="field">
          Transport
          <select bind:value={form.transport}>
            <option value="tcp">TCP</option>
            <option value="udp">UDP</option>
          </select>
        </label>
        <label class="field">
          Motion from
          <select bind:value={form.settings.motion_source}>
            <option value="luma">The picture</option>
            <option value="onvif">The camera (ONVIF)</option>
            <option value="both">Both</option>
          </select>
        </label>
      </div>
      <fieldset class="stack">
        <legend>Sign-in to the camera</legend>
        <p class="dim">
          {camera?.has_credentials
            ? "A user name and password are stored. Type new ones to replace them."
            : "None stored."}
        </p>
        <div class="fields">
          <label class="field">
            User name <input autocomplete="off" bind:value={form.username} />
          </label>
          <label class="field">
            Password
            <input type="password" autocomplete="new-password" bind:value={form.password} />
          </label>
        </div>
        {#if camera?.has_credentials}
          <label class="check">
            <input type="checkbox" bind:checked={form.clearCredentials} />
            Forget the stored ones
          </label>
        {/if}
      </fieldset>
      <div class="row">
        {#each SWITCHES as { key, label } (key)}
          <label class="check">
            <input
              type="checkbox"
              bind:checked={
                () => form?.settings[key] === true,
                (on) => form && Object.assign(form.settings, { [key]: on })
              }
            />
            {label}
          </label>
        {/each}
      </div>
      <details>
        <summary>Tuning</summary>
        <div class="fields">
          {#each NUMBERS as { key, label, min, max, step } (key)}
            <label class="field">
              {label}
              <input
                type="number"
                {min}
                {max}
                {step}
                required
                bind:value={
                  () => form?.settings[key] as number,
                  (value) => form && Object.assign(form.settings, { [key]: value })
                }
              />
            </label>
          {/each}
        </div>
      </details>
      <div class="row">
        <button class="primary" disabled={saving.busy}>Save camera</button>
        {#if saved}<span class="ok" role="status">Saved.</span>{/if}
      </div>
      {#if saving.error !== null}<p class="error" role="alert">{saving.error}</p>{/if}
    </form>

    <RecordingForm {cameraId} />

    <section class="panel stack">
      <h2>Remove</h2>
      <p class="dim">Removing the camera deletes its footage.</p>
      <div>
        <button class="danger" onclick={() => void remove()} disabled={removing.busy}>
          Remove camera
        </button>
      </div>
      {#if removing.error !== null}<p class="error" role="alert">{removing.error}</p>{/if}
    </section>
  {/if}
</div>

<style>
  summary {
    cursor: pointer;
    margin-bottom: 0.6rem;
  }
</style>
