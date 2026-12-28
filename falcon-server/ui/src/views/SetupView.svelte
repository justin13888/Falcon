<script lang="ts">
  // First-run setup (adr/0005): shown while `GET /api/setup` says no account
  // exists. The operator pastes the one-time token the server logged at
  // startup and chooses the first admin's credentials; on success the UI
  // signs straight in as that admin. The server enforces every rule; the
  // two checks here only save a round trip. An account can as well come from
  // the identity provider, where the server has one.
  import { auth, completeSetup, loginWithIssuer } from "../lib/auth";

  let { oidc }: { oidc: boolean } = $props();

  /** Mirrors falcon-api's `MIN_PASSWORD_CHARS`; the server is authoritative. */
  const MIN_PASSWORD_CHARS = 8;

  let setupToken = $state("");
  let username = $state("");
  let password = $state("");
  let confirm = $state("");
  let busy = $state(false);
  let failure = $state<string | null>(null);

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    if ([...password].length < MIN_PASSWORD_CHARS) {
      failure = `password must be at least ${MIN_PASSWORD_CHARS} characters`;
      return;
    }
    if (password !== confirm) {
      failure = "the passwords do not match";
      return;
    }
    busy = true;
    failure = await completeSetup(setupToken.trim(), username.trim(), password);
    busy = false;
  }
</script>

<section class="panel stack">
  <h1>First-run setup</h1>
  <p class="dim">
    No account exists yet. Create the first administrator with the one-time setup token
    the server printed in its log at startup.
  </p>
  <form class="stack" onsubmit={submit}>
    <label class="field">
      Setup token
      <input
        type="password"
        name="setup-token"
        autocomplete="off"
        spellcheck="false"
        bind:value={setupToken}
        required
      />
    </label>
    <label class="field">
      Admin username
      <input
        type="text"
        name="username"
        autocomplete="username"
        autocapitalize="none"
        spellcheck="false"
        bind:value={username}
        required
      />
    </label>
    <label class="field">
      Password
      <input
        type="password"
        name="new-password"
        autocomplete="new-password"
        minlength={MIN_PASSWORD_CHARS}
        bind:value={password}
        required
      />
    </label>
    <label class="field">
      Confirm password
      <input
        type="password"
        name="confirm-password"
        autocomplete="new-password"
        bind:value={confirm}
        required
      />
    </label>
    <button type="submit" class="primary" disabled={busy}>{busy ? "Creating…" : "Create admin and sign in"}</button>
  </form>
  {#if oidc}
    <button type="button" onclick={loginWithIssuer} disabled={busy}>
      Sign in with your identity provider
    </button>
  {/if}
  {#if failure !== null}
    <p class="error" role="alert">{failure}</p>
  {:else if $auth.detail}
    <p class="error" role="alert">{$auth.detail}</p>
  {/if}
</section>

<style>
  section {
    max-width: 26rem;
    margin: 2rem auto;
  }
</style>
