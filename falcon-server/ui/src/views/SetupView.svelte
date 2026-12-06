<script lang="ts">
  // First-run setup (adr/0005): shown while `GET /api/setup` says no account
  // exists. The operator pastes the one-time token the server logged at
  // startup and chooses the first admin's credentials; on success the UI
  // signs straight in as that admin. The server enforces every rule; the
  // two checks here only save a round trip.
  import { completeSetup } from "../lib/auth";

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

<section class="panel">
  <h2>First-run setup</h2>
  <p class="dim">
    No account exists yet. Create the first administrator with the one-time setup token
    the server printed in its log at startup.
  </p>
  <form onsubmit={submit}>
    <label>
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
    <label>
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
    <label>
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
    <label>
      Confirm password
      <input
        type="password"
        name="confirm-password"
        autocomplete="new-password"
        bind:value={confirm}
        required
      />
    </label>
    <button type="submit" disabled={busy}>{busy ? "Creating…" : "Create admin and sign in"}</button>
    {#if failure !== null}<p class="error" role="alert">{failure}</p>{/if}
  </form>
</section>

<style>
  .panel {
    max-width: 26rem;
    margin: 2rem auto;
    padding: 1.25rem;
    background: var(--panel);
    border-radius: 6px;
  }
  form {
    display: grid;
    gap: 0.75rem;
  }
  label {
    display: grid;
    gap: 0.25rem;
    color: var(--dim);
  }
  input {
    font: inherit;
    padding: 0.35rem 0.5rem;
    background: var(--bg);
    color: var(--text);
    border: 1px solid var(--dim);
    border-radius: 4px;
  }
  button {
    font: inherit;
    padding: 0.35rem 0.7rem;
    background: var(--accent);
    color: var(--bg);
    border: 1px solid var(--accent);
    border-radius: 4px;
    cursor: pointer;
  }
  button:disabled {
    opacity: 0.6;
    cursor: default;
  }
  .error {
    margin: 0;
  }
</style>
