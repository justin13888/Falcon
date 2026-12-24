// What every screen test has: a server of its own, the app signed in to it,
// and `settled`, the checks no screen is excused from.
import { createRequire } from "node:module";

import { test as base, expect, type Page } from "playwright/test";

import { FakeApi } from "./fake-api";

const AXE = createRequire(import.meta.url).resolve("axe-core/axe.min.js");

interface Violation {
  id: string;
  help: string;
  nodes: { html: string; failureSummary?: string }[];
}

/**
 * The screen as it stands is usable: it fits the window's width, is titled, and has nothing the
 * WCAG 2.2 A and AA rules of axe-core find.
 */
export async function settled(page: Page): Promise<void> {
  await expect(page.locator("main h1")).toBeVisible();
  const [content, window] = await page.evaluate(() => [
    document.documentElement.scrollWidth,
    document.documentElement.clientWidth,
  ]);
  expect(content, "the page must not scroll sideways").toBeLessThanOrEqual(window ?? 0);
  // `evaluate` is not bound by the page's own content policy.
  if (!(await page.evaluate(() => "axe" in globalThis))) {
    const { readFile } = await import("node:fs/promises");
    await page.evaluate(await readFile(AXE, "utf8"));
  }
  const violations = await page.evaluate(async () => {
    const { axe } = globalThis as unknown as {
      axe: { run(root: Document, options: object): Promise<{ violations: Violation[] }> };
    };
    const tags = ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa"];
    return (await axe.run(document, { runOnly: tags })).violations;
  });
  const report = violations.flatMap(({ id, help, nodes }) =>
    nodes.map((node) => `${id}: ${help}\n  ${node.html}\n  ${node.failureSummary ?? ""}`),
  );
  expect(report).toEqual([]);
}

export const test = base.extend<{ api: FakeApi }>({
  // biome-ignore lint/correctness/noEmptyPattern: Playwright reads a fixture's needs from it.
  api: async ({}, use) => {
    const api = new FakeApi();
    await api.start();
    await use(api);
    await api.stop();
  },
  baseURL: async ({ api }, use) => use(api.url),
  page: async ({ page }, use) => {
    const faults: string[] = [];
    page.on("pageerror", (error) => faults.push(String(error)));
    page.on("console", (message) => {
      // The fake has no video, and a refusal under test is logged too: what
      // is left is the app's own errors and content policy violations.
      if (message.type() === "error" && !message.text().startsWith("Failed to load resource")) {
        faults.push(message.text());
      }
    });
    await use(page);
    expect(faults, "the app logged errors").toEqual([]);
  },
});

export { expect };
