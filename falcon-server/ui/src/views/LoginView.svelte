<script lang="ts">
  // Password sign-in for local accounts (adr/0005): posts to
  // `POST /api/auth/login`, which sets the HttpOnly session cookie. The
  // server answers every bad credential with the same message, so the form
  // shows that message as it is. Until the first attempt it shows the auth
  // store's detail: why setup or the identity provider ended here. A server
  // that has an identity provider also gets its button, and one without
  // local accounts gets nothing else.
  import { auth, loginWithIssuer, signIn } from "../lib/auth";

  let { oidc, localAccounts }: { oidc: boolean; localAccounts: boolean } = $props();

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

<section class="panel stack">
  <h1>Sign in</h1>
  {#if localAccounts}
    <form class="stack" onsubmit={submit}>
      <label class="field">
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
      <label class="field">
        Password
        <input
          type="password"
          name="password"
          autocomplete="current-password"
          bind:value={password}
          required
        />
      </label>
      <button type="submit" class="primary" disabled={busy}>{busy ? "Signing in…" : "Sign in"}</button>
    </form>
  {/if}
  {#if oidc}
    <button type="button" class={{ primary: !localAccounts }} onclick={loginWithIssuer} disabled={busy}>
      Sign in with your identity provider
    </button>
  {/if}
  {#if failure !== null}
    <p class="error" role="alert">{failure}</p>
  {:else if $auth.detail}
    <p class="error" role="alert">{$auth.detail}</p>
  {/if}
  {#if $auth.phase === "error"}
    <button type="button" onclick={() => location.reload()}>Try again</button>
  {/if}
</section>

<style>
  section {
    max-width: 22rem;
    margin: 2rem auto;
  }
</style>
