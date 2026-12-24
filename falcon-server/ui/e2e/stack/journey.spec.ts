// What an operator does on the first day, against the real server, a real
// camera stream and the bundled detector: sets Falcon up, adds a camera
// through the doctor, watches it, is told that somebody came by, and takes
// the footage away.
import { createHmac } from "node:crypto";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";

import { expect, type Page, test } from "playwright/test";

const PASSWORD = "correct horse battery staple";

interface Delivery {
  headers: Record<string, string | string[] | undefined>;
  body: string;
}

/** A webhook receiver, which Falcon reaches in this network namespace as `caddy`. */
async function receiver() {
  const received: Delivery[] = [];
  const server = createServer((request, response) => {
    let body = "";
    request.setEncoding("utf8");
    request.on("data", (chunk: string) => (body += chunk));
    request.on("end", () => {
      received.push({ headers: request.headers, body });
      response.writeHead(204).end();
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "0.0.0.0", resolve));
  return {
    received,
    url: `http://caddy:${(server.address() as AddressInfo).port}/alerts`,
    close: () => server.close(),
  };
}

const go = (page: Page, name: string) =>
  page.getByRole("navigation", { name: "Main" }).getByRole("link", { name }).click();

test("from an empty server to an alert and an export", async ({ page }) => {
  const webhook = await receiver();

  await test.step("set up and sign in", async () => {
    await page.goto("/ui");
    await page.getByLabel("Setup token").fill(process.env.SETUP_TOKEN ?? "");
    await page.getByLabel("Admin username").fill("alice");
    await page.getByLabel("Password", { exact: true }).fill(PASSWORD);
    await page.getByLabel("Confirm password").fill(PASSWORD);
    await page.getByRole("button", { name: "Create admin and sign in" }).click();
    await expect(page.getByRole("heading", { name: "Live" })).toBeVisible();
    await page.getByRole("button", { name: "Sign out" }).click();
    await page.getByLabel("Username").fill("alice");
    await page.getByLabel("Password").fill(PASSWORD);
    await page.getByRole("button", { name: "Sign in" }).click();
    await expect(page.getByRole("heading", { name: "Live" })).toBeVisible();
  });

  await test.step("add a camera the doctor passed", async () => {
    await go(page, "Cameras");
    await page.getByRole("link", { name: "Add camera" }).click();
    await page.getByLabel("Name", { exact: true }).fill("Gate");
    await page.getByLabel("RTSP URL").fill("rtsp://camera:8554/nowhere");
    await page.getByRole("button", { name: "Check camera" }).click();
    await expect(page.getByText("Falcon cannot record this camera.")).toBeVisible({
      timeout: 100_000,
    });

    await page.getByLabel("RTSP URL").fill("rtsp://camera:8554/main");
    await page.getByLabel("Substream URL").fill("rtsp://camera:8554/sub");
    await page.getByRole("button", { name: "Check camera" }).click();
    await expect(page.getByRole("button", { name: "Add camera" })).toBeVisible({
      timeout: 100_000,
    });
    await page.getByRole("button", { name: "Add camera" }).click();
    await expect(page.getByRole("heading", { name: "Gate" })).toBeVisible();
  });

  await test.step("have alerts sent to a webhook", async () => {
    await go(page, "Alerts");
    await page.getByRole("button", { name: "Away" }).click();
    await page.getByLabel("Channel name").fill("Receiver");
    await page.getByLabel("URL").fill(webhook.url);
    await page.getByRole("button", { name: "Add channel" }).click();
    await page.getByRole("button", { name: "New rule" }).click();
    await page.getByLabel("Rule name").fill("Somebody at the gate");
    await page.getByLabel("Only these objects").fill("person");
    await page.getByRole("button", { name: "Save rule" }).click();
    await expect(page.getByText("Somebody at the gate")).toBeVisible();
  });
  const secret = await page.locator("code").innerText();

  await test.step("watch it live over LL-HLS", async () => {
    // The player holds a request open for a part that is not made yet.
    const blocking = page.waitForRequest((r) => /[?&]_HLS_msn=\d+/.test(r.url()));
    await go(page, "Live");
    await blocking;
    const video = page.getByLabel("Gate, live");
    const shown = () =>
      video.evaluate((v: HTMLVideoElement) => ({ at: v.currentTime, width: v.videoWidth }));
    await expect.poll(async () => (await shown()).width).toBe(640);
    const { at } = await shown();
    await expect.poll(async () => (await shown()).at).toBeGreaterThan(at + 2);

    await page.getByRole("button", { name: "Show Gate at full quality" }).click();
    await expect.poll(async () => (await shown()).width).toBe(1280);
  });

  await test.step("be told that somebody came by", async () => {
    const toast = page.getByRole("status").getByRole("link", { name: /person/i });
    await expect(toast).toBeVisible({ timeout: 90_000 });
    await expect.poll(() => webhook.received.length).toBeGreaterThan(0);
    const [{ headers, body } = { headers: {}, body: "" }] = webhook.received;
    expect(JSON.parse(body)).toMatchObject({
      event: "alert.notification",
      notification: { trigger: "review_item", labels: ["person"] },
    });
    const signature = /^t=(\d+),v1=([0-9a-f]+)$/.exec(String(headers["x-falcon-signature"]));
    const mac = createHmac("sha256", secret).update(`${signature?.[1]}.${body}`).digest("hex");
    expect(signature?.[2]).toBe(mac);

    await go(page, "Review");
    await expect(page.getByRole("heading", { name: "person" }).first()).toBeVisible();
  });

  await test.step("export what was recorded as an MP4", async () => {
    await go(page, "Cameras");
    await page.getByRole("link", { name: "Gate", exact: true }).click();
    await page.getByRole("main").getByRole("link", { name: "Playback" }).click();
    const bar = page.getByRole("slider", { name: "Playback position" });
    const footage = page.getByLabel("Footage of Gate");
    const state = () => footage.evaluate((v: HTMLVideoElement) => v.readyState);
    await expect.poll(state).toBeGreaterThanOrEqual(1 /* HAVE_METADATA */);
    await bar.press("End");
    await expect.poll(state).toBeGreaterThanOrEqual(2 /* HAVE_CURRENT_DATA */);
    await page.getByRole("button", { name: "End here" }).click();
    for (let i = 0; i < 3; i++) await bar.press("ArrowLeft");
    await page.getByRole("button", { name: "Start here" }).click();
    await page.getByRole("button", { name: "Export MP4" }).click();
    await expect(page.getByRole("heading", { name: "Exports" })).toBeVisible();
    const download = page.waitForEvent("download");
    await page.getByRole("link", { name: "Download" }).click();
    const file = await (await download).path();
    const bytes = await readFile(file);
    expect(bytes.subarray(4, 8).toString("latin1")).toBe("ftyp");
    // Long enough to hold the seconds selected, and playable as it is.
    const video = await page.evaluate(async (mp4) => {
      const v = document.createElement("video");
      v.src = URL.createObjectURL(new Blob([Uint8Array.from(atob(mp4), (c) => c.charCodeAt(0))]));
      await new Promise((resolve, reject) => {
        v.onloadeddata = resolve;
        v.onerror = () => reject(new Error(v.error?.message));
      });
      return { seconds: v.duration, width: v.videoWidth };
    }, bytes.toString("base64"));
    expect(video.width).toBe(1280);
    expect(video.seconds).toBeGreaterThan(5);
  });

  webhook.close();
});
