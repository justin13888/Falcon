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
  /** Running build's version — part of the AGPL-3.0 s13 source offer. */
  version: string | null;
  /** Exact commit, when the build recorded one; null otherwise. */
  revision: string | null;
  /** SPDX licence identifier of the running build. */
  license: string | null;
  /** Where to obtain the Corresponding Source for this version. */
  sourceUrl: string | null;
}

const PLACEHOLDER = "__FALCON_UI_CONFIG__";

/**
 * Parse the raw `falcon-config` payload. Pure, so the parsing rules are
 * unit-testable without a DOM: the repository's vitest setup runs in node,
 * and a jsdom dependency to test string handling would not earn its place.
 *
 * An empty or unsubstituted payload behaves as dev-noauth rather than
 * throwing (the `vite dev` server, or a hand-served dist/), which is
 * exactly what a dev server accepts.
 */
export function parseConfig(raw: string): FalconUiConfig {
  if (raw === "" || raw === PLACEHOLDER) {
    console.warn("falcon-config not injected; assuming dev-noauth");
    return { ...EMPTY };
  }
  try {
    const parsed = JSON.parse(raw) as Partial<FalconUiConfig>;
    return {
      authEnabled: parsed.authEnabled === true,
      issuer: str(parsed.issuer),
      audience: str(parsed.audience),
      clientId: str(parsed.clientId),
      version: str(parsed.version),
      revision: str(parsed.revision),
      license: str(parsed.license),
      sourceUrl: str(parsed.sourceUrl),
    };
  } catch (e) {
    console.error("falcon-config unparseable; assuming dev-noauth", e);
    return { ...EMPTY };
  }
}

/** Read the injected config from the shell's meta tag. */
export function loadConfig(): FalconUiConfig {
  const meta = document.querySelector<HTMLMetaElement>('meta[name="falcon-config"]');
  return parseConfig(meta?.content ?? "");
}

/** The shape used whenever the shell carried no usable config. */
const EMPTY: FalconUiConfig = {
  authEnabled: false,
  issuer: null,
  audience: null,
  clientId: null,
  version: null,
  revision: null,
  license: null,
  sourceUrl: null,
};

const str = (v: unknown): string | null => (typeof v === "string" && v !== "" ? v : null);
