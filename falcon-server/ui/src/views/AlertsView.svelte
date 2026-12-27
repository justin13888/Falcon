<script lang="ts">
  // What the caller is told of, when and where. Rules and channels are each
  // user's own; arming is the household's.
  import { onMount } from "svelte";

  import ArmingPanel from "../components/ArmingPanel.svelte";
  import ChannelsPanel from "../components/ChannelsPanel.svelte";
  import RuleEditor from "../components/RuleEditor.svelte";
  import { api, ok, type Schemas } from "../lib/api";
  import { cameraName } from "../lib/cameras";
  import { words } from "../lib/format";
  import { ruleToInput, withheldWarning } from "../lib/rules";
  import { Task } from "../lib/task.svelte";

  type Rule = Schemas["AlertRule"];

  let rules = $state<Rule[] | null>(null);
  /** The rule in the form, or "new"; null while there is no form. */
  let editing = $state<Rule | "new" | null>(null);
  const task = new Task();

  async function read() {
    rules = await ok(api.GET("/api/alerts/rules"));
  }
  onMount(() => void task.run(read));

  async function toggle(rule: Rule) {
    const warning = withheldWarning(rule, rule.cameras, rule.camera_groups);
    if (warning !== null && !confirm(`${warning} Save it?`)) return;
    await task.run(async () => {
      const body = { ...ruleToInput(rule), enabled: !rule.enabled };
      const path = { rule_id: rule.id };
      await ok(api.PUT("/api/alerts/rules/{rule_id}", { params: { path }, body }));
      await read();
    });
  }

  async function remove(rule: Rule) {
    if (!confirm(`Delete the rule "${rule.name}"?`)) return;
    await task.run(async () => {
      const path = { rule_id: rule.id };
      await ok(api.DELETE("/api/alerts/rules/{rule_id}", { params: { path } }));
      await read();
    });
  }

  const summary = (rule: Rule) =>
    [
      rule.triggers.map(words).join(", "),
      rule.labels.join(", "),
      rule.cameras.map($cameraName).join(", "),
      `armed for ${rule.arming_modes.join(" or ")}`,
    ]
      .filter((part) => part !== "")
      .join(" · ");
</script>

<div class="page">
  <h1>Alerts</h1>
  <ArmingPanel />
  <section class="panel stack">
    <h2>Rules</h2>
    {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
    <ul class="plain lines">
      {#each rules ?? [] as rule (rule.id)}
        <li>
          <strong>{rule.name}</strong>
          <span class="dim">{summary(rule)}</span>
          <span class="row spread">
            <button
              aria-pressed={rule.enabled}
              aria-label={`${rule.enabled ? "On" : "Off"}: ${rule.name}`}
              disabled={task.busy}
              onclick={() => void toggle(rule)}
            >
              {rule.enabled ? "On" : "Off"}
            </button>
            <button aria-label={`Edit the rule ${rule.name}`} onclick={() => (editing = rule)}>
              Edit
            </button>
            <button
              class="danger"
              aria-label={`Delete the rule ${rule.name}`}
              disabled={task.busy}
              onclick={() => void remove(rule)}
            >
              Delete
            </button>
          </span>
        </li>
      {:else}
        <li class="dim">{rules === null ? "Loading…" : "No rules: nothing raises an alert."}</li>
      {/each}
    </ul>
    {#if editing !== null}
      {#key editing}
        <RuleEditor
          rule={editing === "new" ? null : editing}
          onclose={(saved) => {
            editing = null;
            if (saved) void task.run(read);
          }}
        />
      {/key}
    {:else}
      <div><button onclick={() => (editing = "new")}>New rule</button></div>
    {/if}
  </section>
  <ChannelsPanel {rules} onrule={read} />
</div>
