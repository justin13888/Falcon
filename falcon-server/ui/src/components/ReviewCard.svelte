<script lang="ts">
  // One review item: a picture of it, what was in it, and what the caller may
  // do with it. Reviewed is the caller's own mark; the others are everyone's.
  import { untrack } from "svelte";

  import { api, ok, type Schemas } from "../lib/api";
  import { cameraName } from "../lib/cameras";
  import { dateTime, duration, percent, words } from "../lib/format";
  import { stillPath } from "../lib/images";
  import { canOperate } from "../lib/me";
  import { link } from "../lib/router";
  import { Task } from "../lib/task.svelte";
  import { whileVisible } from "../lib/visible";
  import ApiImage from "./ApiImage.svelte";

  let {
    entry,
    onchange,
  }: {
    entry: Schemas["ReviewedItem"];
    onchange: (entry: Schemas["ReviewedItem"]) => void;
  } = $props();

  const item = $derived(entry.item);
  const at = $derived(encodeURIComponent(item.started_at));
  const params = $derived({ params: { path: { review_item_id: item.id } } });
  const names = $derived(item.labels.map(words).join(", ") || "motion");
  const task = new Task();
  /** How long after the last news of an item its picture may still be on its way. */
  const FRESH_MS = 60_000;
  const ASK_AGAIN_MS = 5_000;

  /** Undefined until asked for, null when there is none. */
  let still = $state<Schemas["Still"] | null>();
  let visible = $state(false);

  async function findStill(id: string) {
    let found: Schemas["Still"] | undefined;
    try {
      const rows = await ok(
        api.GET("/api/stills", { params: { query: { review_item_id: id, limit: 10 } } }),
      );
      found = rows.find((row) => row.kind === "snapshot") ?? rows[0];
    } catch {
      // Shown as none.
    }
    still = found ?? still ?? null;
  }

  // An item is heard of before its picture is stored: it is asked for again
  // with each news of the item, and once a little after.
  $effect(() => {
    const { id, ended_at } = item;
    if (!visible || untrack(() => still)) return;
    void findStill(id);
    if (ended_at && Date.now() - Date.parse(ended_at) > FRESH_MS) return;
    const again = setTimeout(() => {
      if (!still) void findStill(id);
    }, ASK_AGAIN_MS);
    return () => clearTimeout(again);
  });

  function watch() {
    visible = true;
    return () => {
      visible = false;
    };
  }

  const reviewed = () =>
    task.run(async () =>
      onchange(
        await ok(
          entry.reviewed_at
            ? api.DELETE("/api/review/{review_item_id}/reviewed", params)
            : api.PUT("/api/review/{review_item_id}/reviewed", params),
        ),
      ),
    );

  const update = (request: Promise<Schemas["ReviewItem"]>) =>
    task.run(async () => onchange({ ...entry, item: await request }));

  const bookmark = () =>
    update(
      ok(
        item.bookmarked_at
          ? api.DELETE("/api/review/{review_item_id}/bookmarked", params)
          : api.PUT("/api/review/{review_item_id}/bookmarked", params),
      ),
    );

  const falsePositive = () =>
    update(
      ok(
        item.false_positive_at
          ? api.DELETE("/api/review/{review_item_id}/false-positive", params)
          : api.PUT("/api/review/{review_item_id}/false-positive", params),
      ),
    );
</script>

<li class={entry.reviewed_at ? "panel stack reviewed" : "panel stack"} {@attach whileVisible(watch)}>
  {#if still}
    <ApiImage path={stillPath(still.id)} alt={`${names} at ${$cameraName(item.camera_id)}`} />
  {:else}
    <div class="empty dim">{still === null ? "No picture" : ""}</div>
  {/if}
  <div class="row">
    <span class="tag {item.severity === 'alert' ? 'bad' : 'dim'}">{item.severity}</span>
    <h3>{names}</h3>
    <span class="dim spread">{$cameraName(item.camera_id)}</span>
  </div>
  {#if item.description}
    <p>{item.description} <span class="dim">(described by a model, may be wrong)</span></p>
  {/if}
  <p class="dim">
    <a href={`/ui/playback/${item.camera_id}?at=${at}`} onclick={link}>
      {dateTime(item.started_at)}
    </a>
    {#if item.ended_at}
      for {duration((Date.parse(item.ended_at) - Date.parse(item.started_at)) / 1000)}
    {:else}
      and still going on
    {/if}
    {#if item.zones.length > 0}in {item.zones.join(", ")}{/if}
    {#each Object.entries(item.label_scores ?? {}) as [label, score] (label)}
      · {words(label)} {percent(Number(score))}
    {/each}
  </p>
  <div class="row">
    <button aria-pressed={!!entry.reviewed_at} disabled={task.busy} onclick={() => void reviewed()}>
      Reviewed
    </button>
    {#if $canOperate}
      <button
        aria-pressed={!!item.bookmarked_at}
        disabled={task.busy}
        onclick={() => void bookmark()}
      >
        Bookmark
      </button>
      <button
        aria-pressed={!!item.false_positive_at}
        disabled={task.busy}
        onclick={() => void falsePositive()}
      >
        Not real
      </button>
    {/if}
  </div>
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
</li>

<style>
  li {
    align-content: start;
  }
  .reviewed {
    border: 1px solid var(--line);
    background: none;
  }
  .empty {
    display: grid;
    place-items: center;
    aspect-ratio: 16/9;
    background: #000;
  }
</style>
