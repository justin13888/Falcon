// Static frontend configuration, served as part of the app shell
// (docs/server/ops-ui.md, docs/api/auth.md): the server replaces the
// `falcon-config` meta placeholder with HTML-escaped JSON at startup. The
// frontend never asks Falcon for issuer metadata — it fetches the issuer's
// own discovery document itself (auth.ts).

export interface FalconUiConfig {
  /** `auth.enabled`: false is the dev-noauth path — skip login entirely. */
  authEnabled: boolean;
  /** `auth.issuer`: OIDC issuer URL (null under dev-noauth). */
  issuer: string | null;
  /** `auth.audience`: the audience Falcon verifies (null under dev-noauth). */
  audience: string | null;
  /** `auth.browser_client_id`: the public OIDC client id for browser PKCE. */
  clientId: string | null;
}

const PLACEHOLDER = "__FALCON_UI_CONFIG__";

/**
 * Read the injected config from the shell's meta tag. When the placeholder
 * was never substituted (the `vite dev` server, or a hand-served dist/), the
 * app behaves as dev-noauth rather than crashing: requests simply go out
 * unauthenticated, which is exactly what a dev server accepts.
 */
export function loadConfig(): FalconUiConfig {
  const meta = document.querySelector<HTMLMetaElement>('meta[name="falcon-config"]');
  const raw = meta?.content ?? "";
  if (raw === "" || raw === PLACEHOLDER) {
    console.warn("falcon-config not injected; assuming dev-noauth");
    return { authEnabled: false, issuer: null, audience: null, clientId: null };
  }
  try {
    const parsed = JSON.parse(raw) as Partial<FalconUiConfig>;
    return {
      authEnabled: parsed.authEnabled === true,
      issuer: typeof parsed.issuer === "string" ? parsed.issuer : null,
      audience: typeof parsed.audience === "string" ? parsed.audience : null,
      clientId: typeof parsed.clientId === "string" ? parsed.clientId : null,
    };
  } catch (e) {
    console.error("falcon-config unparseable; assuming dev-noauth", e);
    return { authEnabled: false, issuer: null, audience: null, clientId: null };
  }
}
