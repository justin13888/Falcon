<script lang="ts">
  // The kept faces of people who were not recognised, those that look alike
  // together, to be named or discarded. The grouping is a suggestion, so each
  // face is chosen.
  import { onMount } from "svelte";

  import { api, ok, type Schemas } from "../lib/api";
  import { cameraName } from "../lib/cameras";
  import { dateTime } from "../lib/format";
  import { Task } from "../lib/task.svelte";
  import ApiImage from "./ApiImage.svelte";

  let {
    identities,
    onenrolled,
  }: { identities: Schemas["FaceIdentity"][]; onenrolled: () => void } = $props();

  /** The most faces one request may enroll. */
  const MOST = 10;

  let groups = $state<Schemas["UnassignedFaceGroup"][]>([]);
  let chosen = $state<string[]>([]);
  let identityId = $state("");
  let name = $state("");
  const task = new Task();

  async function read() {
    groups = await ok(api.GET("/api/faces/unassigned"));
    const kept = new Set(groups.flatMap((group) => group.faces.map((face) => face.id)));
    chosen = chosen.filter((id) => kept.has(id));
  }
  onMount(() => void task.run(read));

  async function assign(event: SubmitEvent) {
    event.preventDefault();
    const assigned = await task.run(async () => {
      const who = identityId === "" ? { name } : { identity_id: identityId };
      const body = { ...who, face_ids: chosen };
      await ok(api.POST("/api/faces/unassigned/enrollments", { body }));
      [chosen, name] = [[], ""];
      await read();
    });
    if (assigned) onenrolled();
  }

  async function discard() {
    await task.run(async () => {
      for (const id of chosen) {
        const path = { face_id: id };
        await ok(api.DELETE("/api/faces/unassigned/{face_id}", { params: { path } }));
      }
      await read();
    });
  }
</script>

<section class="panel stack">
  <h2>Not recognised</h2>
  {#if groups.length === 0}
    <p class="dim">None kept. Settings, Faces, "memory enabled" keeps them.</p>
  {/if}
  {#each groups as group, index (group.faces[0]?.id)}
    <fieldset>
      <legend>Alike, group {index + 1}</legend>
      <ul class="plain faces">
        {#each group.faces as face (face.id)}
          <li>
            <label class="field">
              <ApiImage path={`/api/faces/unassigned/${face.id}/image`} alt="A face" />
              <span class="check">
                <input type="checkbox" value={face.id} bind:group={chosen} />
                {$cameraName(face.camera_id)}, {dateTime(face.seen_at)}
              </span>
            </label>
          </li>
        {/each}
      </ul>
    </fieldset>
  {/each}
  {#if chosen.length > 0}
    <form class="row" onsubmit={assign}>
      <label class="check">
        These are
        <select bind:value={identityId}>
          <option value="">somebody new</option>
          {#each identities as identity (identity.id)}
            <option value={identity.id}>{identity.name}</option>
          {/each}
        </select>
      </label>
      {#if identityId === ""}
        <label class="check">named <input bind:value={name} required /></label>
      {/if}
      <button class="primary" disabled={task.busy || chosen.length > MOST}>
        Enroll {chosen.length}
      </button>
      <button type="button" class="danger" disabled={task.busy} onclick={() => void discard()}>
        Discard {chosen.length}
      </button>
      {#if chosen.length > MOST}<span class="warn">At most {MOST} at once.</span>{/if}
    </form>
  {/if}
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
</section>

<style>
  .faces {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(9rem, 1fr));
    gap: 0.6rem;
  }
</style>
