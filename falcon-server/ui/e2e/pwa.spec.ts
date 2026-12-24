// The app installs, and opens without the server (adr/0079).
import { expect, settled, test } from "./fixtures";

test("the manifest and its icons are what a browser installs from", async ({ page, request }) => {
  await page.goto("/ui");
  const href = await page.locator('link[rel="manifest"]').getAttribute("href");
  const response = await request.get(href ?? "");
  expect(response.headers()["content-type"]).toBe("application/manifest+json");
  const manifest = (await response.json()) as {
    start_url: string;
    scope: string;
    display: string;
    icons: { src: string; sizes: string; purpose?: string }[];
  };
  expect(manifest).toMatchObject({ start_url: "/ui", scope: "/ui", display: "standalone" });
  // What Chromium asks for: a 192 and a 512 pixel icon that are what they say.
  const drawn = await page.evaluate(
    (sources) =>
      Promise.all(
        sources.map(async (src) => {
          const image = new Image();
          image.src = src;
          await image.decode();
          return `${image.naturalWidth}x${image.naturalHeight}`;
        }),
      ),
    manifest.icons.map((icon) => icon.src),
  );
  expect(drawn).toEqual(manifest.icons.map((icon) => icon.sizes));
  expect(drawn).toEqual(expect.arrayContaining(["192x192", "512x512"]));
  expect(manifest.icons.some((icon) => icon.purpose === "maskable")).toBe(true);

  // And the browser's own opinion of it.
  const devtools = await page.context().newCDPSession(page);
  const { errors } = await devtools.send("Page.getAppManifest");
  expect(errors).toEqual([]);
});

test("opens without the server once installed, and holds nothing of the cameras", async ({
  page,
  context,
}) => {
  await page.goto("/ui");
  await expect(page.getByLabel("Front door, live")).toBeVisible();
  const scope = await page.evaluate(async () => (await navigator.serviceWorker.ready).scope);
  expect(new URL(scope).pathname).toBe("/ui");
  // Loaded again, the page and its requests go through the worker.
  await page.reload();
  await expect(page.getByLabel("Front door, live")).toBeVisible();
  const kept = await page.evaluate(async () => {
    const names = await caches.keys();
    const caught = await Promise.all(
      names.map(async (name) => (await (await caches.open(name)).keys()).map((r) => r.url)),
    );
    return caught.flat().map((url) => new URL(url).pathname);
  });
  expect(kept.length).toBeGreaterThan(5);
  for (const path of kept) expect(path).toMatch(/^\/ui($|\/)/);

  await context.setOffline(true);
  await page.goto("/ui/review");
  await expect(page.getByRole("alert")).toContainText("Cannot reach the server");
  await expect(page.getByRole("link", { name: "Source code" })).toBeVisible();
  await settled(page);
  await context.setOffline(false);
  await page.getByRole("button", { name: "Try again" }).click();
  await expect(page.getByRole("heading", { name: "Review" })).toBeVisible();
});
