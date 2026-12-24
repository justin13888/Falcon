// Vite build of the Falcon web app (docs/server/ops-ui.md).
//
// - `base: '/ui/'`: the bundle is served by the falcon binary under `/ui`.
// - `publicDir: 'vendor'`: vendored, SHA-256-pinned third-party assets
//   (hls.min.js) are copied byte-identical into dist/ rather than bundled,
//   so the pin in ops-ui.md stays verifiable against the shipped file.
// - The production `dist/` is not committed; the `embed-ui` feature embeds it
//   (falcon-server/src/ui.rs).
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";

import { svelte } from "@sveltejs/vite-plugin-svelte";
import { defineConfig, type Plugin } from "vite";

const BASE = "/ui/";
const ICONS = ["icon-192.png", "icon-512.png", "maskable-512.png", "apple-touch-icon.png"];

/** What makes the app installable (adr/0079): the manifest, its icons and the service worker. */
function pwa(): Plugin {
  const read = (path: string) => readFile(new URL(path, import.meta.url));
  return {
    name: "falcon-pwa",
    apply: "build",
    transformIndexHtml: () =>
      [
        { rel: "manifest", href: `${BASE}manifest.webmanifest` },
        { rel: "icon", type: "image/svg+xml", href: `${BASE}icons/icon.svg` },
        { rel: "apple-touch-icon", href: `${BASE}icons/apple-touch-icon.png` },
      ].map((attrs) => ({ tag: "link", attrs, injectTo: "head" as const })),
    async generateBundle(_options, bundle) {
      const emit = (fileName: string, source: string | Uint8Array) =>
        this.emitFile({ type: "asset", fileName, source });
      const player = await read("vendor/hls.min.js");
      const files = new Map<string, string | Uint8Array>([["hls.min.js", player]]);
      for (const output of Object.values(bundle)) {
        // The page itself is held by the worker as the server last sent it.
        if (output.fileName.endsWith(".html")) continue;
        files.set(output.fileName, output.type === "chunk" ? output.code : output.source);
      }
      for (const name of ["icon.svg", ...ICONS]) {
        const icon = await read(`pwa/${name}`);
        emit(`icons/${name}`, icon);
        files.set(`icons/${name}`, icon);
      }
      emit("manifest.webmanifest", await read("pwa/manifest.json"));

      const worker = (await read("pwa/sw.js")).toString();
      const version = createHash("sha256").update(worker);
      for (const name of [...files.keys()].sort()) {
        version.update(name).update(files.get(name) ?? "");
      }
      const listed = JSON.stringify([...files.keys()].sort().map((name) => BASE + name));
      emit(
        "sw.js",
        worker
          .replace("${__VERSION__}", version.digest("hex").slice(0, 16))
          .replace("__FILES__", listed),
      );
    },
  };
}

export default defineConfig({
  base: BASE,
  publicDir: "vendor",
  plugins: [svelte(), pwa()],
  build: {
    target: "es2022",
    // Every file on its own: the CSP allows no inlined script or style.
    assetsInlineLimit: 0,
  },
});
