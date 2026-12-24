<script lang="ts">
  import { untrack } from "svelte";

  import { api, ok, type Schemas } from "../lib/api";
  import { emptyRule, formToRule, ruleProblem, ruleToForm, TRIGGERS } from "../lib/rules";
  import { Task } from "../lib/task.svelte";
  import CameraPicker from "./CameraPicker.svelte";

  let {
    rule,
    onclose,
  }: {
    /** Null makes a new one. */
    rule: Schemas["AlertRule"] | null;
    onclose: (saved: boolean) => void;
  } = $props();

  const form = $state(untrack(() => (rule === null ? emptyRule() : ruleToForm(rule))));
  const seen = $derived(form.triggers.includes("review_item"));
  const task = new Task();

  async function save(event: SubmitEvent) {
    event.preventDefault();
    const saved = await task.run(async () => {
      const problem = ruleProblem(form);
      if (problem !== null) throw new Error(problem);
      const body = formToRule(form);
      await (rule === null
        ? ok(api.POST("/api/alerts/rules", { body }))
        : ok(
            api.PUT("/api/alerts/rules/{rule_id}", {
              params: { path: { rule_id: rule.id } },
              body,
            }),
          ));
    });
    if (saved) onclose(true);
  }
</script>

<form class="stack" onsubmit={save}>
  <h3>{rule === null ? "New rule" : "Edit rule"}</h3>
  <div class="fields">
    <label class="field">Rule name <input maxlength="64" bind:value={form.name} required /></label>
    <label class="field">
      Then silent for (s)
      <input type="number" min="0" max="86400" required bind:value={form.cooldownSeconds} />
    </label>
  </div>
  <label class="check"><input type="checkbox" bind:checked={form.enabled} /> On</label>
  <fieldset class="row">
    <legend>Tell me when</legend>
    {#each TRIGGERS as { value, label } (value)}
      <label class="check">
        <input type="checkbox" {value} bind:group={form.triggers} />
        {label}
      </label>
    {/each}
  </fieldset>
  <fieldset class="row">
    <legend>While armed for</legend>
    <label class="check"><input type="checkbox" value="home" bind:group={form.modes} /> Home</label>
    <label class="check"><input type="checkbox" value="away" bind:group={form.modes} /> Away</label>
    <label class="check">
      <input type="checkbox" bind:checked={form.faultsFollowArming} /> Faults, too, only then
    </label>
  </fieldset>
  {#if seen}
    <fieldset class="stack">
      <legend>What is seen</legend>
      <div class="row">
        <label class="check">
          <input type="checkbox" value="alert" bind:group={form.severities} /> Alerts
        </label>
        <label class="check">
          <input type="checkbox" value="detection" bind:group={form.severities} /> Detections
        </label>
      </div>
      <div class="fields">
        <label class="field">
          Only these objects <input placeholder="any; or person, car" bind:value={form.labels} />
        </label>
        <label class="field">
          Only in these zones <input placeholder="any; or driveway" bind:value={form.zones} />
        </label>
      </div>
    </fieldset>
  {/if}
  <CameraPicker
    legend="Only these cameras (none chosen: all)"
    bind:cameraIds={form.cameras}
    bind:groupIds={form.groups}
  />
  {#if rule !== null && rule.withheld_cameras + rule.withheld_camera_groups > 0}
    <p class="warn">
      This rule also names cameras or groups you can no longer see. Saving drops them.
    </p>
  {/if}
  <div class="fields">
    {#if form.triggers.includes("camera_offline") || form.triggers.includes("camera_online")}
      <label class="field">
        Offline after (s)
        <input type="number" min="10" max="86400" required bind:value={form.offlineSeconds} />
      </label>
    {/if}
    {#if form.triggers.includes("replication_lag")}
      <label class="field">
        Lagging after (s)
        <input type="number" min="60" max="2592000" required bind:value={form.lagSeconds} />
      </label>
    {/if}
  </div>
  <fieldset class="row">
    <legend>Quiet hours</legend>
    <label class="check">
      <input type="checkbox" bind:checked={form.quiet} /> Do not push to phones
    </label>
    {#if form.quiet}
      <label class="check">
        from <input type="time" required bind:value={form.quietFrom} />
      </label>
      <label class="check">to <input type="time" required bind:value={form.quietTo} /></label>
    {/if}
  </fieldset>
  <div class="row">
    <button class="primary" disabled={task.busy}>Save rule</button>
    <button type="button" onclick={() => onclose(false)}>Cancel</button>
  </div>
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
</form>
