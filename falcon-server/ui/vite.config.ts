// Vite build for the Falcon frontend (docs/server/ops-ui.md).
//
// - `base: '/ui/'`: the bundle is served by the falcon binary under `/ui`.
// - `publicDir: 'vendor'`: vendored, SHA-256-pinned third-party assets
//   (hls.min.js) are copied byte-identical into dist/ rather than bundled,
//   so the pin in ops-ui.md stays verifiable against the shipped file.
// - The production `dist/` is committed and embedded into the binary via
//   `include_dir!` (falcon-server/src/ui.rs); CI rebuilds and fails on drift.
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { defineConfig } from "vite";

export default defineConfig({
  base: "/ui/",
  publicDir: "vendor",
  plugins: [svelte()],
  build: {
    target: "es2022",
    // Deterministic-enough output for the CI drift guard: no inlined asset
    // hashing surprises; everything JS/CSS goes through the normal pipeline.
    assetsInlineLimit: 0,
  },
});
