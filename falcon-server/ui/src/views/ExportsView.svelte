<script lang="ts">
  // Export jobs and their files (adr/0042). An administrator sees everyone's.
  import { onMount } from "svelte";

  import { api, ok, type Schemas } from "../lib/api";
  import { apiHeaders, token } from "../lib/auth";
  import { cameraName } from "../lib/cameras";
  import { bytes, dateTime, duration, percent } from "../lib/format";
  import { Task } from "../lib/task.svelte";

  let jobs = $state<Schemas["Export"][] | null>(null);
  const reading = new Task();
  const acting = new Task();
  let timer: ReturnType<typeof setTimeout> | undefined;
  let open = true;

  const waiting = (job: Schemas["Export"]) => job.status === "queued" || job.status === "running";

  async function read() {
    clearTimeout(timer);
    await reading.run(async () => {
      jobs = (await ok(api.GET("/api/exports"))).reverse();
    });
    // Nothing announces a finished job, so it is asked after.
    clearTimeout(timer);
    if (open && jobs?.some(waiting)) timer = setTimeout(() => void read(), 2_000);
  }

  onMount(() => {
    void read();
    return () => {
      open = false;
      clearTimeout(timer);
    };
  });

  async function remove(job: Schemas["Export"]) {
    await acting.run(async () => {
      const path = { export_id: job.id };
      await ok(api.DELETE("/api/exports/{export_id}", { params: { path } }));
      await read();
    });
  }

  const fileName = (job: Schemas["Export"]) =>
    `${$cameraName(job.camera_id)} ${job.from.slice(0, 19).replaceAll(":", "-")}.mp4`;

  /** A link the browser follows cannot carry a bearer token, so the file is fetched with it. */
  async function save(event: MouseEvent, url: string, name: string) {
    const bearer = token();
    if (bearer === null) return;
    event.preventDefault();
    await acting.run(async () => {
      const response = await fetch(url, { headers: apiHeaders("GET", bearer, false) });
      if (!response.ok) throw new Error(`The download failed (HTTP ${response.status}).`);
      const file = URL.createObjectURL(await response.blob());
      const anchor = document.createElement("a");
      anchor.href = file;
      anchor.download = name;
      anchor.click();
      setTimeout(() => URL.revokeObjectURL(file), 60_000);
    });
  }
</script>

<div class="page">
  <h1>Exports</h1>
  {#if reading.error !== null}<p class="error" role="alert">{reading.error}</p>{/if}
  {#if acting.error !== null}<p class="error" role="alert">{acting.error}</p>{/if}
  {#if jobs === null}
    {#if reading.error === null}<p class="dim">Loading…</p>{/if}
  {:else if jobs.length === 0}
    <p class="dim">No exports. Select a part of a camera's timeline to make one.</p>
  {:else}
    <ul class="plain lines panel">
      {#each jobs as job (job.id)}
        <li>
          <strong>{$cameraName(job.camera_id)}</strong>
          <span>
            {dateTime(job.from)}, {duration((Date.parse(job.to) - Date.parse(job.from)) / 1000)}
            {#if job.timelapse}(timelapse){/if}
          </span>
          {#if job.status === "ready"}
            <span class="dim">{bytes(job.size_bytes ?? 0)}</span>
          {:else if job.status === "failed"}
            <span class="error">{job.error ?? "failed"}</span>
          {:else}
            <span class="warn">
              {job.status}{job.total_fragments
                ? `, ${percent((job.scanned_fragments ?? 0) / job.total_fragments)}`
                : ""}
            </span>
          {/if}
          <span class="row spread">
            {#if job.status === "ready" && job.download_url}
              <a
                class="button primary"
                href={job.download_url}
                download={fileName(job)}
                onclick={(event) => void save(event, job.download_url ?? "", fileName(job))}
              >
                Download
              </a>
            {/if}
            {#if job.status === "ready" && job.manifest_url}
              <a
                class="button"
                href={job.manifest_url}
                download={`${fileName(job)}.manifest.json`}
                title="A signed statement of what the file is, to check it with later"
                onclick={(event) =>
                  void save(event, job.manifest_url ?? "", `${fileName(job)}.manifest.json`)}
              >
                Manifest
              </a>
            {/if}
            <button class="danger" disabled={acting.busy} onclick={() => void remove(job)}>
              Delete
            </button>
          </span>
        </li>
      {/each}
    </ul>
  {/if}
</div>
