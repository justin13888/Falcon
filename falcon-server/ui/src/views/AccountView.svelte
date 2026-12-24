<script lang="ts">
  // The caller's own password, sessions and API tokens.
  import { api, ok, type Schemas } from "../lib/api";
  import { dateTime, fromLocalInput } from "../lib/format";
  import { me } from "../lib/me";
  import { Task } from "../lib/task.svelte";

  const SCOPES: Schemas["TokenScope"][] = ["view", "operate", "admin"];

  let sessions = $state<Schemas["SessionInfo"][]>([]);
  let tokens = $state<Schemas["ApiTokenInfo"][]>([]);
  let currentPassword = $state("");
  let newPassword = $state("");
  let changed = $state(false);
  let tokenName = $state("");
  let scope = $state<Schemas["TokenScope"]>("view");
  let expires = $state("");
  let created = $state<string | null>(null);
  const reading = new Task();
  const changing = new Task();
  const tokening = new Task();

  async function read() {
    [sessions, tokens] = await Promise.all([
      ok(api.GET("/api/me/sessions")),
      ok(api.GET("/api/me/tokens")),
    ]);
  }
  // The development principal has no account to ask about.
  $effect(() => {
    if ($me?.id) void reading.run(read);
  });

  async function changePassword(event: SubmitEvent) {
    event.preventDefault();
    changed = await changing.run(async () => {
      const body = { current_password: currentPassword, new_password: newPassword };
      await ok(api.PUT("/api/me/password", { body }));
      await read();
    });
    [currentPassword, newPassword] = ["", ""];
  }

  const endSession = (id: string) =>
    reading.run(async () => {
      const path = { session_id: id };
      await ok(api.DELETE("/api/me/sessions/{session_id}", { params: { path } }));
      await read();
    });

  async function createToken(event: SubmitEvent) {
    event.preventDefault();
    await tokening.run(async () => {
      const body: Schemas["CreateApiToken"] = {
        name: tokenName,
        // Each permission takes in those before it.
        scopes: SCOPES.slice(0, SCOPES.indexOf(scope) + 1),
        expires_at: fromLocalInput(expires),
      };
      created = (await ok(api.POST("/api/me/tokens", { body }))).token;
      tokenName = "";
      await read();
    });
  }

  const revoke = (id: string) =>
    tokening.run(async () => {
      const path = { token_id: id };
      await ok(api.DELETE("/api/me/tokens/{token_id}", { params: { path } }));
      await read();
    });
</script>

<div class="page">
  <h1>Account</h1>
  <p>{$me?.username ?? "Nobody"} <span class="tag dim">{$me?.role ?? "signed out"}</span></p>
  {#if $me && !$me.id}
    <p class="dim">Authentication is turned off, so there is no account here.</p>
  {:else}
    <form class="panel stack" onsubmit={changePassword}>
      <h2>Password</h2>
      <div class="fields">
        <label class="field">
          Current password
          <input
            type="password"
            autocomplete="current-password"
            bind:value={currentPassword}
            required
          />
        </label>
        <label class="field">
          New password
          <input
            type="password"
            autocomplete="new-password"
            minlength="8"
            bind:value={newPassword}
            required
          />
        </label>
      </div>
      <div class="row">
        <button class="primary" disabled={changing.busy}>Change password</button>
        {#if changed}<span class="ok" role="status">Changed.</span>{/if}
      </div>
      {#if changing.error !== null}<p class="error" role="alert">{changing.error}</p>{/if}
    </form>

    <section class="panel stack">
      <h2>Signed in</h2>
      {#if reading.error !== null}<p class="error" role="alert">{reading.error}</p>{/if}
      <ul class="plain lines">
        {#each sessions as session (session.id)}
          <li>
            <span>{session.transport === "cookie" ? "Browser" : "App"}</span>
            <span class="dim">
              since {dateTime(session.created_at)}, until {dateTime(session.expires_at)}
            </span>
            {#if session.current}
              <span class="tag ok spread">this one</span>
            {:else}
              <button
                class="spread"
                disabled={reading.busy}
                onclick={() => void endSession(session.id)}
              >
                Sign out
              </button>
            {/if}
          </li>
        {:else}
          <li class="dim">{reading.busy ? "Loading…" : "No sessions."}</li>
        {/each}
      </ul>
    </section>

    <section class="panel stack">
      <h2>API tokens</h2>
      <ul class="plain lines">
        {#each tokens as token (token.id)}
          <li>
            <strong>{token.name}</strong>
            <span class="tag dim">{token.scopes.at(-1)}</span>
            <span class="dim">
              {token.expires_at ? `until ${dateTime(token.expires_at)}` : "does not expire"}
            </span>
            <button
              class="danger spread"
              disabled={tokening.busy}
              aria-label={`Revoke the token ${token.name}`}
              onclick={() => void revoke(token.id)}
            >
              Revoke
            </button>
          </li>
        {:else}
          <li class="dim">No tokens.</li>
        {/each}
      </ul>
      {#if created !== null}
        <p class="warn" role="status">Shown only now: <code>{created}</code></p>
      {/if}
      <form class="fields" onsubmit={createToken}>
        <label class="field">Token name <input bind:value={tokenName} required /></label>
        <label class="field">
          May
          <select bind:value={scope}>
            {#each SCOPES.filter((s) => $me?.permissions.includes(s)) as value (value)}
              <option {value}>{value}</option>
            {/each}
          </select>
        </label>
        <label class="field">
          Expires (optional) <input type="datetime-local" bind:value={expires} />
        </label>
        <div class="row"><button disabled={tokening.busy}>Create token</button></div>
      </form>
      {#if tokening.error !== null}<p class="error" role="alert">{tokening.error}</p>{/if}
    </section>
  {/if}
</div>
