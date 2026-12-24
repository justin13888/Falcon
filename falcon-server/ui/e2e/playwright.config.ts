// The screen tests (docs/server/ops-ui.md "Tests"): every screen on a phone
// and on a desktop, over the built app. `mise run ui:e2e`.
import { defineConfig, devices } from "playwright/test";

export default defineConfig({
  testDir: ".",
  // The journey over the compose stack has a config of its own.
  testIgnore: "stack/**",
  outputDir: "results",
  fullyParallel: true,
  forbidOnly: !!process.env.CI,
  // A flake is a defect to fix, never one to hide.
  retries: 0,
  reporter: "list",
  use: { trace: "retain-on-failure" },
  projects: [
    { name: "phone", use: { ...devices["Pixel 7"] } },
    {
      name: "desktop",
      use: { ...devices["Desktop Chrome"], viewport: { width: 1280, height: 800 } },
    },
  ],
});
