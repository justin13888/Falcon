<script lang="ts">
  // The runtime settings (adr/0046), a form built from the document itself, so
  // a setting the API gains is here with it. They are saved whole, and only
  // over the revision that was read.
  import { onMount } from "svelte";

  import { ApiError, api, ok, type Schemas } from "../lib/api";
  import { dateTime, list, words } from "../lib/format";
  import { Task } from "../lib/task.svelte";

  type Section = "ingest" | "detection" | "face" | "plates" | "search" | "descriptions" | "audio";
  type Value = boolean | number | string | string[] | null | undefined;

  const SECTIONS: { key: Section; title: string }[] = [
    { key: "detection", title: "Detection" },
    { key: "face", title: "Faces" },
    { key: "plates", title: "Licence plates" },
    { key: "search", title: "Search in words" },
    { key: "descriptions", title: "Descriptions of events (experimental)" },
    { key: "audio", title: "Sounds" },
    { key: "ingest", title: "Connections to cameras" },
  ];
  const CHOICES: Record<string, Schemas["ExecutionProvider"][]> = {
    execution_provider: ["auto", "openvino", "cpu"],
  };

  let settings = $state<Schemas["Settings"] | null>(null);
  let saved = $state(false);
  let stale = $state(false);
  const task = new Task();

  async function read() {
    settings = await ok(api.GET("/api/settings"));
    stale = false;
  }
  onMount(() => void task.run(read));

  const fields = (section: Section) =>
    settings === null ? [] : (Object.entries(settings[section]) as [string, Value][]);

  function set(section: Section, key: string, value: Value) {
    if (settings !== null) Object.assign(settings[section], { [key]: value });
  }

  /** `read_timeout_seconds` as "read timeout (s)". */
  const label = (key: string) =>
    words(key.replace(/_seconds$/, " (s)").replace("sha256", "SHA-256"));

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (settings === null) return;
    const { revision, ingest, detection, face, plates, search, descriptions, audio } = settings;
    saved = await task.run(async () => {
      try {
        const body = {
          revision,
          ingest,
          detection,
          face,
          plates,
          search,
          descriptions,
          audio,
        };
        settings = await ok(api.PUT("/api/settings", { body }));
      } catch (e) {
        stale = e instanceof ApiError && e.status === 409;
        throw e;
      }
    });
  }
</script>

<div class="page">
  <h1>Settings</h1>
  <p class="dim">
    Saving starts every camera's analysis and recording again on the new settings, which takes a
    few seconds. Settings the server cannot run are put back.
  </p>
  {#if settings !== null}
    <form class="page" onsubmit={save} oninput={() => (saved = false)}>
      {#each SECTIONS as { key: section, title } (section)}
        <section class="panel stack">
          <h2>{title}</h2>
          <div class="fields">
            {#each fields(section) as [key, value] (key)}
              {#if typeof value === "boolean"}
                <label class="check">
                  <input
                    type="checkbox"
                    checked={value}
                    onchange={(e) => set(section, key, e.currentTarget.checked)}
                  />
                  {label(key)}
                </label>
              {:else if CHOICES[key]}
                <label class="field">
                  {label(key)}
                  <select {value} onchange={(e) => set(section, key, e.currentTarget.value)}>
                    {#each CHOICES[key] as choice (choice)}<option>{choice}</option>{/each}
                  </select>
                </label>
              {:else if typeof value === "number"}
                <label class="field">
                  {label(key)}
                  <input
                    type="number"
                    step="any"
                    min="0"
                    required
                    {value}
                    onchange={(e) => {
                      const typed = e.currentTarget.valueAsNumber;
                      if (!Number.isNaN(typed)) set(section, key, typed);
                    }}
                  />
                </label>
              {:else if Array.isArray(value)}
                <label class="field">
                  {label(key)}
                  <input
                    value={value.join(", ")}
                    onchange={(e) => set(section, key, list(e.currentTarget.value))}
                  />
                </label>
              {:else}
                <label class="field">
                  {label(key)}
                  <input
                    value={value ?? ""}
                    autocapitalize="none"
                    spellcheck="false"
                    onchange={(e) =>
                      set(
                        section,
                        key,
                        e.currentTarget.value === "" && key.endsWith("sha256")
                          ? null
                          : e.currentTarget.value,
                      )}
                  />
                </label>
              {/if}
            {/each}
          </div>
        </section>
      {/each}
      <div class="row">
        <button class="primary" disabled={task.busy}>
          {task.busy ? "Applying…" : "Save settings"}
        </button>
        {#if stale}
          <button type="button" onclick={() => void task.run(read)}>Read them again</button>
        {/if}
        {#if saved}<span class="ok" role="status">Saved and running.</span>{/if}
        <span class="dim">
          {settings.updated_at ? `Last saved ${dateTime(settings.updated_at)}` : "Never changed"}
        </span>
      </div>
    </form>
  {:else if task.error === null}
    <p class="dim">Loading…</p>
  {/if}
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
</div>
