<script lang="ts">
  // Password sign-in for local accounts (adr/0005): posts to
  // `POST /api/auth/login`, which sets the HttpOnly session cookie. The
  // server answers every bad credential with the same message, so the form
  // shows that message as it is. Until the first attempt it shows the auth
  // store's detail: why setup or OIDC sign-in ended here. Deployments with
  // OIDC configured also get the identity-provider button.
  import { auth, loginWithIssuer, signIn } from "../lib/auth";

  let { oidc }: { oidc: boolean } = $props();

  let username = $state("");
  let password = $state("");
  let busy = $state(false);
  let failure = $state<string | null>(null);

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    busy = true;
    failure = await signIn(username.trim(), password);
    busy = false;
    // Never keep a typed password around after the attempt.
    password = "";
  }
</script>

<section class="panel">
  <h2>Sign in</h2>
  <form onsubmit={submit}>
    <label>
      Username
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
        name="password"
        autocomplete="current-password"
        bind:value={password}
        required
      />
    </label>
    <button type="submit" disabled={busy}>{busy ? "Signing in…" : "Sign in"}</button>
    {#if failure !== null}
      <p class="error" role="alert">{failure}</p>
    {:else if $auth.detail}
      <p class="error" role="alert">{$auth.detail}</p>
    {/if}
  </form>
  {#if oidc}
    <p class="alt">
      <button type="button" class="link" onclick={() => void loginWithIssuer()} disabled={busy}>
        Sign in with your identity provider
      </button>
    </p>
  {/if}
</section>

<style>
  .panel {
    max-width: 22rem;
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
  button.link {
    background: none;
    color: var(--accent);
    border-color: transparent;
    padding: 0;
  }
  .error {
    margin: 0;
  }
  .alt {
    margin: 1rem 0 0;
  }
</style>
