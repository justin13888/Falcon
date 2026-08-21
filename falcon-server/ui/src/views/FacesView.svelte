<script lang="ts">
  // Face management (ops-ui.md "Face management", S73): identity list with
  // deletion, enrollment through `enrollFace`, and live match review over
  // the `faceMatches` subscription. The schema's enrollment input takes a
  // raw embedding vector (api/graphql.md `EnrollFaceInput`), so enrollment
  // here is a validated JSON-paste of that vector — the UI does not invent a
  // server-side image-upload route that does not exist. Both mutations are
  // admin-gated and audited server-side.
  import { onMount } from "svelte";

  import { describeError, gql, subscribe, type SubscriptionStatus } from "../lib/graphql";
  import { isAdmin } from "../lib/me";

  interface Identity {
    id: string;
    name: string;
    description: string | null;
    createdAt: string;
  }

  interface FaceMatch {
    id: string;
    cameraId: string;
    identityId: string;
    identityName: string;
    similarity: number;
    occurredAt: string;
  }

  const MAX_MATCH_ROWS = 50;

  let identities = $state<Identity[] | null>(null);
  let error = $state<string | null>(null);

  let matches = $state<FaceMatch[]>([]);
  let matchStatus = $state<SubscriptionStatus>("connecting");

  // Enrollment form.
  let enrollName = $state("");
  let enrollIdentityId = $state("");
  let embeddingJson = $state("");
  let enrollError = $state<string | null>(null);
  let enrollBusy = $state(false);
  let enrolled = $state(false);

  async function load() {
    try {
      const data = await gql<{ faceIdentities: Identity[] }>(
        "{ faceIdentities(limit: 500) { id name description createdAt } }",
      );
      identities = data.faceIdentities;
      error = null;
    } catch (e) {
      error = describeError(e);
    }
  }

  onMount(() => {
    void load();
    return subscribe<{ faceMatches: FaceMatch }>(
      `subscription { faceMatches { id cameraId identityId identityName similarity occurredAt } }`,
      (data) => {
        matches = [data.faceMatches, ...matches].slice(0, MAX_MATCH_ROWS);
      },
      (s) => {
        matchStatus = s;
      },
    );
  });

  /** Parse and validate the pasted embedding: a JSON array of finite numbers. */
  function parseEmbedding(raw: string): number[] | string {
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch {
      return "embedding must be valid JSON (e.g. [0.031, -0.114, …])";
    }
    if (!Array.isArray(parsed) || parsed.length === 0) {
      return "embedding must be a non-empty JSON array of numbers";
    }
    if (!parsed.every((v): v is number => typeof v === "number" && Number.isFinite(v))) {
      return "embedding must contain only finite numbers";
    }
    return parsed;
  }

  async function enroll(e: SubmitEvent) {
    e.preventDefault();
    enrollError = null;
    enrolled = false;
    const embedding = parseEmbedding(embeddingJson);
    if (typeof embedding === "string") {
      enrollError = embedding;
      return;
    }
    enrollBusy = true;
    try {
      await gql<{ enrollFace: { id: string } }>(
        `mutation ($input: EnrollFaceInput!) { enrollFace(input: $input) { id } }`,
        {
          input: {
            name: enrollName,
            embedding,
            ...(enrollIdentityId === "" ? {} : { identityId: enrollIdentityId }),
          },
        },
      );
      enrollName = "";
      enrollIdentityId = "";
      embeddingJson = "";
      enrolled = true;
      await load();
    } catch (err) {
      enrollError = describeError(err);
    } finally {
      enrollBusy = false;
    }
  }

  async function remove(identity: Identity) {
    if (!confirm(`Delete face identity "${identity.name}"? It stops matching immediately.`)) return;
    try {
      await gql<{ deleteFaceIdentity: boolean }>(
        `mutation ($id: ID!) { deleteFaceIdentity(id: $id) }`,
        { id: identity.id },
      );
      await load();
    } catch (err) {
      error = describeError(err);
    }
  }

  const matchStatusLabel = $derived(
    matchStatus === "live"
      ? "(live)"
      : matchStatus === "retrying"
        ? "(disconnected — retrying)"
        : "(connecting…)",
  );
</script>

<section>
  <h2>Face identities</h2>
  {#if error !== null}
    <p class="error">{error}</p>
  {/if}
  {#if identities === null}
    <p class="dim">loading…</p>
  {:else if identities.length === 0}
    <p class="dim">no identities enrolled</p>
  {:else}
    <ul class="identities">
      {#each identities as identity (identity.id)}
        <li>
          <span class="name">{identity.name}</span>
          {#if identity.description}<span class="dim">{identity.description}</span>{/if}
          <span class="dim">enrolled {new Date(identity.createdAt).toLocaleDateString()}</span>
          {#if $isAdmin}
            <button onclick={() => void remove(identity)}>delete</button>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}

  {#if $isAdmin}
    <form class="enroll" onsubmit={enroll}>
      <h3>Enroll a face</h3>
      <label>name <input type="text" bind:value={enrollName} required /></label>
      <label>
        identity
        <select bind:value={enrollIdentityId}>
          <option value="">new identity</option>
          {#each identities ?? [] as identity (identity.id)}
            <option value={identity.id}>add to: {identity.name}</option>
          {/each}
        </select>
      </label>
      <label class="embedding">
        embedding (JSON array)
        <textarea
          bind:value={embeddingJson}
          rows="4"
          placeholder="[0.031, -0.114, …]"
          required
        ></textarea>
      </label>
      <p class="dim note">
        The API enrolls a raw face embedding vector (for the ArcFace pipeline: 512 floats,
        api/graphql.md). Paste the JSON array produced by your enrollment tooling — the UI
        validates the shape but does not compute embeddings from images.
      </p>
      <div class="submit">
        <button type="submit" disabled={enrollBusy}>enroll</button>
        {#if enrollError !== null}<span class="error">{enrollError}</span>{/if}
        {#if enrolled}<span class="ok-note">enrolled — the matcher refreshes immediately</span>{/if}
      </div>
    </form>
  {/if}
</section>

<section>
  <h2>Face matches <span class="dim">{matchStatusLabel}</span></h2>
  <ul class="matches">
    {#if matches.length === 0}
      <li class="dim">live matches appear here as they happen (no historical match query in the schema)</li>
    {/if}
    {#each matches as match (match.id)}
      <li>
        <span class="at">{new Date(match.occurredAt).toLocaleTimeString()}</span>
        <span class="name">{match.identityName}</span>
        <span class="conf">{(match.similarity * 100).toFixed(0)}%</span>
        <span class="dim cam">{match.cameraId.slice(0, 8)}</span>
      </li>
    {/each}
  </ul>
</section>

<style>
  .identities,
  .matches {
    list-style: none;
    margin: 0;
    padding: 0;
    max-width: 48rem;
  }
  .identities li,
  .matches li {
    display: flex;
    gap: 0.75rem;
    padding: 0.3rem 0.5rem;
    border-bottom: 1px solid #232b34;
    align-items: baseline;
  }
  .name {
    font-weight: 600;
    min-width: 7rem;
  }
  .conf {
    color: var(--dim);
  }
  form.enroll {
    margin-top: 1.25rem;
    display: grid;
    gap: 0.5rem;
    max-width: 40rem;
  }
  form.enroll h3 {
    margin: 0;
    font-size: 0.95rem;
  }
  label {
    display: flex;
    gap: 0.4rem;
    align-items: center;
    color: var(--dim);
  }
  label.embedding {
    align-items: start;
    flex-direction: column;
  }
  input,
  select,
  textarea {
    background: var(--panel);
    color: var(--text);
    border: 1px solid var(--dim);
    border-radius: 4px;
    padding: 0.2rem 0.4rem;
    font: inherit;
  }
  textarea {
    width: 100%;
    resize: vertical;
    font-family: ui-monospace, monospace;
    font-size: 0.85em;
  }
  .note {
    margin: 0;
  }
  .submit {
    display: flex;
    gap: 0.6rem;
    align-items: center;
    flex-wrap: wrap;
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
  .ok-note {
    color: var(--ok);
  }
</style>
