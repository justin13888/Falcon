import { beforeEach, describe, expect, it, vi } from "vitest";

import { parseConfig } from "./config";

const FULL = {
  authEnabled: true,
  localAccounts: false,
  oidc: true,
  version: "0.1.0",
  revision: "cd66a09",
  license: "AGPL-3.0-only",
  sourceUrl: "https://github.com/justin13888/Falcon",
};

describe("parseConfig", () => {
  beforeEach(() => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
  });

  it("parses the injected build identity", () => {
    const cfg = parseConfig(JSON.stringify(FULL));
    expect(cfg.version).toBe("0.1.0");
    expect(cfg.revision).toBe("cd66a09");
    expect(cfg.license).toBe("AGPL-3.0-only");
    expect(cfg.sourceUrl).toBe("https://github.com/justin13888/Falcon");
  });

  it("parses the ways to sign in, passwords unless they are off", () => {
    const cfg = parseConfig(JSON.stringify(FULL));
    expect(cfg.authEnabled).toBe(true);
    expect([cfg.localAccounts, cfg.oidc]).toEqual([false, true]);
    const bare = parseConfig(JSON.stringify({ authEnabled: true }));
    expect([bare.localAccounts, bare.oidc]).toEqual([true, false]);
  });

  // The footer says "this build recorded no revision" rather than rendering
  // something misleading, so an absent revision must survive as null.
  it("keeps an absent revision null rather than inventing one", () => {
    const cfg = parseConfig(JSON.stringify({ ...FULL, revision: null }));
    expect(cfg.revision).toBeNull();
    expect(cfg.version).toBe("0.1.0");
  });

  it("treats an empty-string field as absent", () => {
    const cfg = parseConfig(JSON.stringify({ ...FULL, version: "", sourceUrl: "" }));
    expect(cfg.version).toBeNull();
    expect(cfg.sourceUrl).toBeNull();
  });

  it("yields an all-null build identity when the shell injected nothing", () => {
    const cfg = parseConfig("__FALCON_UI_CONFIG__");
    expect(cfg.version).toBeNull();
    expect(cfg.sourceUrl).toBeNull();
    expect(cfg.authEnabled).toBe(false);
  });

  it("yields an all-null build identity when the payload is unparseable", () => {
    const cfg = parseConfig("{not json");
    expect(cfg.version).toBeNull();
    expect(cfg.license).toBeNull();
    expect(cfg.authEnabled).toBe(false);
  });

  // A non-string where a string is expected must not reach the DOM as an
  // object; the footer renders these values directly.
  it("rejects non-string values rather than passing them through", () => {
    const cfg = parseConfig(JSON.stringify({ ...FULL, version: 1, sourceUrl: { url: "x" } }));
    expect(cfg.version).toBeNull();
    expect(cfg.sourceUrl).toBeNull();
  });
});
