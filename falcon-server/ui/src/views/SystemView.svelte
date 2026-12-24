<script lang="ts">
  // Storage and health: the server's own checks, each camera's measurements,
  // the disks and when they fill, and what an administrator changed.
  import { onMount } from "svelte";

  import CameraState from "../components/CameraState.svelte";
  import { all, api, describeError, ok, type Schemas } from "../lib/api";
  import { onEvent } from "../lib/events";
  import { bytes, dateTime, duration, percent, words } from "../lib/format";
  import { isAdmin } from "../lib/me";
  import { Task } from "../lib/task.svelte";

  let checks = $state<[string, string][]>([]);
  let unreachable = $state<string | null>(null);
  let cameras = $state<Schemas["CameraHealth"][]>([]);
  let events = $state<Schemas["SystemHealth"][]>([]);
  let storage = $state<Schemas["StorageHealth"] | null>(null);
  let audit = $state<Schemas["AuditEntry"][]>([]);
  const reading = new Task();
  const administering = new Task();

  const EVENTS = 50;

  async function readChecks() {
    try {
      // Open to all and outside the API: a probe answers 503 with the same body.
      const response = await fetch("/readyz");
      const body = (await response.json()) as { checks?: Record<string, string> };
      checks = Object.entries(body.checks ?? {});
      unreachable = null;
    } catch (e) {
      unreachable = describeError(e);
    }
  }

  async function read() {
    [cameras, events] = await Promise.all([
      all((limit, offset) =>
        ok(api.GET("/api/system/camera-health", { params: { query: { limit, offset } } })),
      ),
      ok(api.GET("/api/system/health-events", { params: { query: { limit: EVENTS } } })),
    ]);
  }

  function refresh() {
    void readChecks();
    void reading.run(read);
  }

  $effect(() => {
    if (!$isAdmin) return;
    void administering.run(async () => {
      [storage, audit] = await Promise.all([
        ok(api.GET("/api/system/storage-health")),
        ok(api.GET("/api/audit-log", { params: { query: { limit: EVENTS } } })),
      ]);
    });
  });

  onMount(() => {
    refresh();
    const timer = setInterval(refresh, 10_000);
    const stop = onEvent("system_health", (event) => {
      events = [event, ...events].slice(0, EVENTS);
    });
    return () => {
      clearInterval(timer);
      stop();
    };
  });

  const TONES = { up: "ok", degraded: "warn", down: "bad" };

  function forecast(f: Schemas["StorageForecast"] | null | undefined): string {
    if (!f) return "";
    if (f.outcome === "fills" && f.fills_at) return `full around ${dateTime(f.fills_at)}`;
    return { fills: "filling up", full: "full", stable: "not filling up", unknown: "" }[f.outcome];
  }
</script>

<div class="page">
  <h1>System</h1>
  <section class="panel stack">
    <h2>Server</h2>
    {#if unreachable !== null}<p class="error" role="alert">{unreachable}</p>{/if}
    <ul class="plain row">
      {#each checks as [name, status] (name)}
        <li class="tag {status === 'ok' ? 'ok' : 'bad'}">{words(name)}: {status}</li>
      {/each}
    </ul>
  </section>

  {#if $isAdmin}
    <section class="panel stack">
      <h2>Storage</h2>
      {#if administering.error !== null}
        <p class="error" role="alert">{administering.error}</p>
      {/if}
      {#if storage !== null}
        {#each storage.disks as disk (disk.path)}
          <div class="stack disk">
            <p>
              <strong>{disk.path}</strong>
              {#if disk.error}
                <span class="error">{disk.error}</span>
              {:else if disk.total_bytes != null && disk.available_bytes != null}
                {bytes(disk.available_bytes)} free of {bytes(disk.total_bytes)}
              {/if}
            </p>
            {#if disk.total_bytes && disk.available_bytes != null}
              <meter
                aria-label={`Used of ${disk.path}`}
                max={disk.total_bytes}
                value={disk.total_bytes - disk.available_bytes}
              >
                {percent(1 - disk.available_bytes / disk.total_bytes)}
              </meter>
            {/if}
          </div>
        {/each}
        <p class="dim">
          {#if forecast(storage.disk_forecast)}The disk: {forecast(storage.disk_forecast)}.{/if}
          {#if storage.min_free_bytes}
            Footage is deleted early to keep {bytes(storage.min_free_bytes)} free.
          {/if}
        </p>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -- the keyboard scrolls it -->
        <div class="scroll" role="region" aria-label="Footage of each camera" tabindex="0">
          <table>
            <thead>
              <tr>
                <th scope="col">Camera</th>
                <th scope="col">Footage</th>
                <th scope="col">Held</th>
                <th scope="col">Limit</th>
                <th scope="col">Each day</th>
              </tr>
            </thead>
            <tbody>
              {#each storage.cameras as camera (camera.camera_id)}
                <tr>
                  <th scope="row">{camera.name}</th>
                  <td>{bytes(camera.kept_bytes)}</td>
                  <td>{bytes(camera.held_bytes)}</td>
                  <td>
                    {camera.quota_bytes ? bytes(camera.quota_bytes) : "none"}
                    {forecast(camera.quota_forecast)}
                    {#each camera.warnings as warning (warning)}
                      <span class="warn">{words(warning)}</span>
                    {/each}
                  </td>
                  <td>{camera.bytes_per_day == null ? "" : bytes(camera.bytes_per_day)}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </section>
  {/if}

  <section class="panel stack">
    <h2>Cameras</h2>
    {#if reading.error !== null}<p class="error" role="alert">{reading.error}</p>{/if}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- the keyboard scrolls it -->
    <div class="scroll" role="region" aria-label="Health of each camera" tabindex="0">
      <table>
        <thead>
          <tr>
            <th scope="col">Camera</th>
            <th scope="col">State</th>
            <th scope="col">Frame rate</th>
            <th scope="col">Bit rate</th>
            <th scope="col">Gaps</th>
            <th scope="col">Analysis</th>
            <th scope="col">Last footage</th>
          </tr>
        </thead>
        <tbody>
          {#each cameras as camera (camera.camera_id)}
            <tr>
              <th scope="row">{camera.name}</th>
              <td>
                <CameraState state={camera.state} />
                {camera.state === "healthy" ? "" : (camera.state_detail ?? "")}
              </td>
              <td>{camera.fps == null ? "" : `${camera.fps.toFixed(1)} fps`}</td>
              <td>
                {camera.bitrate_bps == null ? "" : `${(camera.bitrate_bps / 1e6).toFixed(2)} Mbit/s`}
              </td>
              <td>
                {camera.gaps
                  ? `${camera.gaps.count} (${duration(camera.gaps.total_seconds)})`
                  : ""}
              </td>
              <td>
                {camera.analysis_rate ? `${camera.analysis_rate.fps.toFixed(1)} fps` : ""}
                {camera.decoder_lag ? `${camera.decoder_lag.p95_seconds.toFixed(2)} s behind` : ""}
              </td>
              <td>{camera.last_footage_at ? dateTime(camera.last_footage_at) : ""}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  </section>

  <section class="panel stack">
    <h2>Health events</h2>
    <ul class="plain lines">
      {#each events as event, index (index)}
        <li>
          <span class="tag {TONES[event.status]}">{event.status}</span>
          <span>{words(event.component)}</span>
          <span class="dim">{event.detail ?? ""}</span>
          <time class="dim spread" datetime={event.recorded_at}>{dateTime(event.recorded_at)}</time>
        </li>
      {:else}
        <li class="dim">None.</li>
      {/each}
    </ul>
  </section>

  {#if $isAdmin}
    <section class="panel stack">
      <h2>Audit log</h2>
      <ul class="plain lines">
        {#each audit as entry (entry.id)}
          <li>
            <strong>{entry.actor}</strong>
            <span>{entry.action}</span>
            <span class="dim">{entry.resource} {entry.resource_id?.slice(0, 8) ?? ""}</span>
            <time class="dim spread" datetime={entry.occurred_at}>
              {dateTime(entry.occurred_at)}
            </time>
          </li>
        {:else}
          <li class="dim">Nothing.</li>
        {/each}
      </ul>
    </section>
  {/if}
</div>

<style>
  .disk {
    gap: 0.2rem;
  }
  meter {
    width: 100%;
  }
</style>
