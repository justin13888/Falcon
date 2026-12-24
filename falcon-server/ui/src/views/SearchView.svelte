<script lang="ts">
  // Finding what happened: by what was in it, who, where and when.
  import { onMount } from "svelte";

  import CameraPicker from "../components/CameraPicker.svelte";
  import ReviewGrid from "../components/ReviewGrid.svelte";
  import { all, api, ok, type Schemas } from "../lib/api";
  import { fromLocalInput, list } from "../lib/format";
  import { type ReviewFilter, ReviewList } from "../lib/review.svelte";

  let labels = $state("");
  let zones = $state("");
  let cameraIds = $state<string[]>([]);
  let groupIds = $state<string[]>([]);
  let identityId = $state("");
  let face = $state<"" | Schemas["FaceLabel"]>("");
  let severity = $state<"" | Schemas["ReviewSeverity"]>("");
  let mark = $state<"" | "reviewed" | "unreviewed" | "bookmarked" | "false_positive">("");
  let minScore = $state<number | null>(null);
  let since = $state("");
  let until = $state("");
  let identities = $state<Schemas["FaceIdentity"][]>([]);
  const results = new ReviewList();

  const MARKS: Record<string, ReviewFilter> = {
    reviewed: { reviewed: true },
    unreviewed: { reviewed: false },
    bookmarked: { bookmarked: true },
    false_positive: { false_positive: true },
  };

  function search(event?: SubmitEvent) {
    event?.preventDefault();
    const [from, to] = [fromLocalInput(since), fromLocalInput(until)];
    void results.search({
      label: list(labels.toLowerCase()),
      zone: list(zones),
      camera_id: cameraIds,
      group_id: groupIds,
      ...(identityId === "" ? {} : { identity_id: [identityId] }),
      ...(face === "" ? {} : { face: [face] }),
      ...(severity === "" ? {} : { severity }),
      // Emptied, a number input holds null or undefined.
      ...(minScore == null ? {} : { min_score: minScore / 100 }),
      ...(from === null ? {} : { since: from }),
      ...(to === null ? {} : { until: to }),
      ...MARKS[mark],
    });
  }

  onMount(() => {
    search();
    all((limit, offset) =>
      ok(api.GET("/api/faces/identities", { params: { query: { limit, offset } } })),
    ).then(
      (rows) => (identities = rows),
      // Searching by person is then not offered.
      () => {},
    );
  });
</script>

<div class="page">
  <h1>Search</h1>
  <form class="panel stack" onsubmit={search}>
    <div class="fields">
      <label class="field">
        Objects <input placeholder="person, car" autocapitalize="none" bind:value={labels} />
      </label>
      <label class="field">Zones <input placeholder="driveway" bind:value={zones} /></label>
      <label class="field">From <input type="datetime-local" bind:value={since} /></label>
      <label class="field">Until <input type="datetime-local" bind:value={until} /></label>
      <label class="field">
        Severity
        <select bind:value={severity}>
          <option value="">Any</option>
          <option value="alert">Alerts</option>
          <option value="detection">Detections</option>
        </select>
      </label>
      <label class="field">
        Marked
        <select bind:value={mark}>
          <option value="">Any</option>
          <option value="unreviewed">Not reviewed</option>
          <option value="reviewed">Reviewed</option>
          <option value="bookmarked">Bookmarked</option>
          <option value="false_positive">Not real</option>
        </select>
      </label>
      <label class="field">
        Least certainty (%)
        <input type="number" min="0" max="100" step="1" bind:value={minScore} />
      </label>
      <label class="field">
        Faces
        <select bind:value={face}>
          <option value="">Any or none</option>
          <option value="known">Known</option>
          <option value="unknown">Unknown</option>
          <option value="cant_tell">Cannot tell</option>
        </select>
      </label>
      {#if identities.length > 0}
        <label class="field">
          Person
          <select bind:value={identityId}>
            <option value="">Anyone</option>
            {#each identities as identity (identity.id)}
              <option value={identity.id}>{identity.name}</option>
            {/each}
          </select>
        </label>
      {/if}
    </div>
    <CameraPicker legend="Only these cameras" bind:cameraIds bind:groupIds />
    <div><button class="primary" disabled={results.task.busy}>Search</button></div>
  </form>
  <ReviewGrid list={results} empty="Nothing matches." />
</div>
