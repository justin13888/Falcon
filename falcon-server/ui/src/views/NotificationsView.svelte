<script lang="ts">
  // The notification centre. Opening it, and staying on it, is seeing what it
  // lists.
  import { onMount } from "svelte";

  import { dateTime, words } from "../lib/format";
  import {
    markSeen,
    notificationHref,
    notifications,
    refreshNotifications,
  } from "../lib/notifications";
  import { link } from "../lib/router";
  import { Task } from "../lib/task.svelte";

  const task = new Task();
  onMount(() => {
    void task.run(refreshNotifications);
    return notifications.subscribe(() => markSeen());
  });
</script>

<div class="page">
  <h1>Notifications</h1>
  {#if task.error !== null}<p class="error" role="alert">{task.error}</p>{/if}
  <p><a href="/ui/alerts" onclick={link}>Choose what you are told of</a></p>
  {#if $notifications.length === 0}
    <p class="dim">{task.busy ? "Loading…" : "Nothing yet."}</p>
  {:else}
    <ul class="plain lines panel">
      {#each $notifications as notification (notification.id)}
        <li>
          <a href={notificationHref(notification)} onclick={link}>{notification.title}</a>
          <span>{notification.body}</span>
          {#if notification.test}<span class="tag dim">test</span>{/if}
          {#if notification.quiet}<span class="tag dim">quiet</span>{/if}
          {#if notification.trigger && notification.trigger !== "review_item"}
            <span class="tag warn">{words(notification.trigger)}</span>
          {/if}
          <time class="dim spread" datetime={notification.created_at}>
            {dateTime(notification.created_at)}
          </time>
        </li>
      {/each}
    </ul>
  {/if}
</div>
