// The journey over the compose stack. `mise run e2e:compose` (deploy/e2e).
import { defineConfig, devices } from "playwright/test";

export default defineConfig({
  testDir: ".",
  outputDir: "../results",
  forbidOnly: !!process.env.CI,
  retries: 0,
  reporter: "list",
  // A camera check takes up to 90 s, and somebody walks by every 30 s.
  timeout: 300_000,
  expect: { timeout: 60_000 },
  use: {
    ...devices["Desktop Chrome"],
    baseURL: "https://localhost",
    // Caddy signs `localhost` with its own authority.
    ignoreHTTPSErrors: true,
    launchOptions: { args: ["--autoplay-policy=no-user-gesture-required"] },
    trace: "retain-on-failure",
  },
});
