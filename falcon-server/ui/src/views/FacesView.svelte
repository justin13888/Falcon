<script lang="ts">
  // Who Falcon knows, enrolling and renaming them, and when each was seen
  // (docs/cv/face.md). Every write is an administrator's and is audited.
  import { onMount } from "svelte";

  import EnrollForm from "../components/EnrollForm.svelte";
  import UnknownFaces from "../components/UnknownFaces.svelte";
  import { all, api, ok, type Schemas } from "../lib/api";
  import { cameraName } from "../lib/cameras";
  import { onEvent } from "../lib/events";
  import { dateTime, percent } from "../lib/format";
  import { isAdmin } from "../lib/me";
  import { link } from "../lib/router";
  import { Task } from "../lib/task.svelte";

  const MATCHES = 100;

  let identities = $state<Schemas["FaceIdentity"][] | null>(null);
  let matches = $state<Schemas["FaceMatch"][]>([]);
  let shownId = $state("");
  let renaming = $state<{ id: string; name: string; description: string } | null>(null);
  const reading = new Task();
  const matching = new Task();
  const changing = new Task();

  const read = () =>
    reading.run(async () => {
      identities = await all((limit, offset) =>
        ok(api.GET("/api/faces/identities", { params: { query: { limit, offset } } })),
      );
    });

  $effect(() => {
    const query = { limit: MATCHES, ...(shownId === "" ? {} : { identity_id: shownId }) };
    void matching.run(async () => {
      const rows = await ok(api.GET("/api/faces/matches", { params: { query } }));
      if (query.identity_id === (shownId || undefined)) matches = rows;
    });
  });

  onMount(() => {
    void read();
    return onEvent("face_match", (match) => {
      if (shownId === "" || match.identity_id === shownId) {
        matches = [match, ...matches.filter((m) => m.id !== match.id)].slice(0, MATCHES);
      }
    });
  });

  async function rename(event: SubmitEvent) {
    event.preventDefault();
    const { id, name, description } = renaming ?? { id: "", name: "", description: "" };
    const renamed = await changing.run(async () => {
      const body = { name, description: description === "" ? null : description };
      const path = { identity_id: id };
      await ok(api.PATCH("/api/faces/identities/{identity_id}", { params: { path }, body }));
    });
    if (!renamed) return;
    renaming = null;
    await read();
  }

  async function remove(identity: Schemas["FaceIdentity"]) {
    if (!confirm(`Forget ${identity.name}? They are no longer recognised.`)) return;
    await changing.run(async () => {
      const path = { identity_id: identity.id };
      await ok(api.DELETE("/api/faces/identities/{identity_id}", { params: { path } }));
      if (shownId === identity.id) shownId = "";
      await read();
    });
  }
</script>

<div class="page">
  <h1>Faces</h1>
  <section class="panel stack">
    <h2>People</h2>
    {#if reading.error !== null}<p class="error" role="alert">{reading.error}</p>{/if}
    <ul class="plain lines">
      {#each identities ?? [] as identity (identity.id)}
        <li>
          <strong>{identity.name}</strong>
          {#if identity.description}<span>{identity.description}</span>{/if}
          <span class="dim">since {dateTime(identity.created_at)}</span>
          {#if $isAdmin}
            <span class="row spread">
              <button
                aria-label={`Rename ${identity.name}`}
                onclick={() =>
                  (renaming = {
                    id: identity.id,
                    name: identity.name,
                    description: identity.description ?? "",
                  })}
              >
                Rename
              </button>
              <button
                class="danger"
                aria-label={`Forget ${identity.name}`}
                disabled={changing.busy}
                onclick={() => void remove(identity)}
              >
                Forget
              </button>
            </span>
          {/if}
        </li>
      {:else}
        <li class="dim">{identities === null ? "Loading…" : "Nobody is enrolled."}</li>
      {/each}
    </ul>
    {#if renaming !== null}
      <form class="fields" onsubmit={rename}>
        <label class="field">New name <input bind:value={renaming.name} required /></label>
        <label class="field">Description <input bind:value={renaming.description} /></label>
        <div class="row">
          <button class="primary" disabled={changing.busy}>Save</button>
          <button type="button" onclick={() => (renaming = null)}>Cancel</button>
        </div>
      </form>
    {/if}
    {#if changing.error !== null}<p class="error" role="alert">{changing.error}</p>{/if}
  </section>

  {#if $isAdmin}
    <UnknownFaces identities={identities ?? []} onenrolled={() => void read()} />
    <EnrollForm identities={identities ?? []} onenrolled={() => void read()} />
  {/if}

  <section class="panel stack">
    <h2>Seen</h2>
    <label class="check">
      Show
      <select bind:value={shownId}>
        <option value="">Everybody</option>
        {#each identities ?? [] as identity (identity.id)}
          <option value={identity.id}>{identity.name}</option>
        {/each}
      </select>
    </label>
    {#if matching.error !== null}<p class="error" role="alert">{matching.error}</p>{/if}
    <ul class="plain lines">
      {#each matches as match (match.id)}
        <li>
          <strong>{match.identity_name}</strong>
          <span class="dim">{percent(match.similarity)} alike</span>
          <span class="dim">{$cameraName(match.camera_id)}</span>
          <a
            class="spread"
            href={`/ui/playback/${match.camera_id}?at=${encodeURIComponent(match.occurred_at)}`}
            onclick={link}
          >
            {dateTime(match.occurred_at)}
          </a>
        </li>
      {:else}
        <li class="dim">{matching.busy ? "Loading…" : "Nobody was recognised."}</li>
      {/each}
    </ul>
  </section>
</div>
