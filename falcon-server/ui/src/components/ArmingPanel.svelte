<script lang="ts">
  // Who is home, which decides the rules that fire (adr/0041), and the
  // schedule that says so by itself.
  import { onMount } from "svelte";

  import { api, ok, type Schemas } from "../lib/api";
  import {
    minuteToTime,
    offsetLabel,
    timeToMinute,
    utcOffsetMinutes,
    WEEKDAYS,
  } from "../lib/format";
  import { canOperate } from "../lib/me";
  import { Task } from "../lib/task.svelte";

  const MODES: { value: Schemas["ArmingMode"]; label: string }[] = [
    { value: "home", label: "Home" },
    { value: "away", label: "Away" },
    { value: "off", label: "Off" },
  ];

  let arming = $state<Schemas["Arming"] | null>(null);
  const task = new Task();
  let saved = $state(false);

  onMount(() => {
    void task.run(async () => (arming = await ok(api.GET("/api/alerts/arming"))));
  });

  async function put(body: Schemas["SetArming"]) {
    saved = await task.run(async () => {
      arming = await ok(api.PUT("/api/alerts/arming", { body }));
    });
  }

  function saveSchedule(event: SubmitEvent) {
    event.preventDefault();
    if (arming === null) return;
    void put({
      mode: arming.effective_mode,
      schedule: arming.schedule,
      utc_offset_minutes: utcOffsetMinutes(),
    });
  }
</script>

<section class="panel stack">
  <h2>Arming</h2>
  {#if arming !== null}
    {@const { effective_mode: current, schedule } = arming}
    <div class="row" role="group" aria-label="Arming mode">
      {#each MODES as { value, label } (value)}
        <button
          aria-pressed={current === value}
          disabled={!$canOperate || task.busy}
          onclick={() => void put({ mode: value })}
        >
          {label}
        </button>
      {/each}
      <span class="dim">
        {current === "off"
          ? "Disarmed: only faults raise alerts."
          : `Rules for "${current}" raise alerts.`}
      </span>
    </div>
    <details>
      <summary>Schedule ({schedule.length === 0 ? "none" : schedule.length})</summary>
      <form class="stack" onsubmit={saveSchedule} oninput={() => (saved = false)}>
        <p class="dim">
          Times are at {offsetLabel(utcOffsetMinutes())} from UTC, this browser's offset now, all
          year round.
        </p>
        {#each schedule as change, index (change)}
          <fieldset class="row">
            <legend>Change {index + 1}</legend>
            {#each WEEKDAYS as day (day)}
              <label class="check">
                <input type="checkbox" value={day} bind:group={change.days} />
                {day.slice(0, 3)}
              </label>
            {/each}
            <label class="check">
              at
              <input
                type="time"
                required
                bind:value={
                  () => minuteToTime(change.minute), (time) => (change.minute = timeToMinute(time))
                }
              />
            </label>
            <label class="check">
              to
              <select bind:value={change.mode}>
                {#each MODES as { value, label } (value)}<option {value}>{label}</option>{/each}
              </select>
            </label>
            <button
              type="button"
              class="danger"
              aria-label={`Delete change ${index + 1}`}
              onclick={() => schedule.splice(index, 1)}
            >
              Delete
            </button>
          </fieldset>
        {/each}
        {#if $canOperate}
          <div class="row">
            <button
              type="button"
              onclick={() => schedule.push({ days: [...WEEKDAYS], minute: 480, mode: "away" })}
            >
              Add a change
            </button>
            <button class="primary" disabled={task.busy}>Save schedule</button>
            {#if saved}<span class="ok" role="status">Saved.</span>{/if}
          </div>
        {/if}
      </form>
    </details>
  {/if}
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
</section>

<style>
  summary {
    cursor: pointer;
    margin-bottom: 0.6rem;
  }
</style>
