<script lang="ts">
  // Enrolling a person from photos (adr/0073).
  import type { Schemas } from "../lib/api";
  import { emptyForm, submitEnrollment } from "../lib/enroll";

  let {
    identities,
    onenrolled,
  }: { identities: Schemas["FaceIdentity"][]; onenrolled: () => void } = $props();

  let form = $state(emptyForm());
  let error = $state<string | null>(null);
  let busy = $state(false);
  let enrolled = $state(false);

  async function enroll(event: SubmitEvent) {
    event.preventDefault();
    enrolled = false;
    busy = true;
    error = await submitEnrollment(form);
    busy = false;
    if (error !== null) return;
    form = emptyForm();
    enrolled = true;
    onenrolled();
  }
</script>

<form class="panel stack" onsubmit={enroll}>
  <h2>Enroll from photos</h2>
  <div class="fields">
    <label class="field">
      Person
      <select bind:value={form.identityId}>
        <option value="">Somebody new</option>
        {#each identities as identity (identity.id)}
          <option value={identity.id}>{identity.name}</option>
        {/each}
      </select>
    </label>
    {#if form.identityId === ""}
      <label class="field">Name <input bind:value={form.name} required /></label>
    {/if}
    <label class="field">
      Photos
      <input
        type="file"
        accept="image/jpeg,image/png"
        multiple
        bind:files={form.files}
        required
      />
    </label>
  </div>
  <p class="dim">
    1 to 10 JPEG or PNG photos, 12 MB in all, each showing this person and nobody else. The photos
    are not kept, only what is needed to recognise the face.
  </p>
  <div class="row">
    <button class="primary" disabled={busy}>Enroll</button>
    {#if enrolled}<span class="ok" role="status">Enrolled.</span>{/if}
  </div>
  {#if error !== null}<p class="error" role="alert">{error}</p>{/if}
</form>
