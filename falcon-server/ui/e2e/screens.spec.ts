// Each screen: that it shows what the server says, that what it offers sends
// the request it stands for, and that it is usable (`settled`).
import { readFile } from "node:fs/promises";

import type { Page } from "playwright/test";

import {
  ago,
  alertRule,
  BOB,
  FRONT,
  notification,
  PASSWORD,
  PERSON_ITEM,
  reviewItem,
  SETUP_TOKEN,
  YARD,
} from "./fake-api";
import { expect, settled, test } from "./fixtures";

/** The page from the navigation, which a phone keeps behind a button. */
async function go(page: Page, name: string) {
  const menu = page.getByRole("button", { name: "Menu" });
  if (await menu.isVisible()) await menu.click();
  await page.getByRole("navigation", { name: "Main" }).getByRole("link", { name }).click();
}

const item = (page: Page, text: string) => page.getByRole("listitem").filter({ hasText: text });

test("first-run setup makes the first account and signs in", async ({ page, api }) => {
  [api.setupRequired, api.signedIn] = [true, false];
  await page.goto("/ui");
  await settled(page);
  await page.getByLabel("Setup token").fill(SETUP_TOKEN);
  await page.getByLabel("Admin username").fill("alice");
  await page.getByLabel("Password", { exact: true }).fill(PASSWORD);
  await page.getByLabel("Confirm password").fill(PASSWORD);
  await page.getByRole("button", { name: "Create admin and sign in" }).click();
  await expect(page.getByRole("heading", { name: "Live" })).toBeVisible();
});

test("first-run setup leaves the way in through the identity provider open", async ({
  page,
  api,
}) => {
  [api.setupRequired, api.signedIn, api.oidc] = [true, false, true];
  api.oidcFailure = "denied";
  await page.goto("/ui");
  const button = page.getByRole("button", { name: "Sign in with your identity provider" });
  await button.click();
  await expect(page.getByRole("alert")).toContainText("did not let you in");
  await settled(page);
  api.oidcFailure = null;
  await button.click();
  await expect(page.getByRole("heading", { name: "Live" })).toBeVisible();
});

test("signing in opens the page that was asked for, and signing out closes it", async ({
  page,
  api,
}) => {
  api.signedIn = false;
  await page.goto("/ui/exports");
  await settled(page);
  // The offer of the source is owed to everyone (AGPL-3.0 section 13).
  await expect(page.getByRole("link", { name: "Source code" })).toBeVisible();
  await page.getByLabel("Username").fill("alice");
  await page.getByLabel("Password").fill("wrong");
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.getByRole("alert")).toHaveText("wrong username or password");
  await page.getByLabel("Password").fill(PASSWORD);
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.getByRole("heading", { name: "Exports" })).toBeVisible();
  await page.getByRole("button", { name: "Sign out" }).click();
  await expect(page.getByRole("heading", { name: "Sign in" })).toBeVisible();
});

test("a session that ends returns to the sign-in form", async ({ page, api }) => {
  await page.goto("/ui");
  await expect(page.getByRole("heading", { name: "Live" })).toBeVisible();
  api.signedIn = false;
  await go(page, "Exports");
  await expect(page.getByRole("heading", { name: "Sign in" })).toBeVisible();
});

test("live: every camera on its substream, the chosen one on its main stream", async ({
  page,
  api,
}) => {
  await page.goto("/ui");
  await expect(page.getByLabel("Front door, live")).toBeVisible();
  await expect(page.getByText("connection refused")).toBeVisible();
  await expect(page.getByText("person", { exact: true })).toBeVisible();
  await settled(page);

  const live = `/api/cameras/${FRONT}/live`;
  await expect.poll(() => api.last("GET", live)?.query.get("stream")).toBeNull();
  const zoom = page.getByRole("button", { name: "Show Front door at full quality" });
  await zoom.click();
  await expect(zoom).toHaveAttribute("aria-pressed", "true");
  await expect.poll(() => api.last("GET", live)?.query.get("stream")).toBe("main");
  await page.keyboard.press("Escape");
  await expect(zoom).toHaveAttribute("aria-pressed", "false");

  await page.getByLabel("Group").selectOption("Outside");
  await expect(page.getByLabel("Front door, live")).toBeHidden();
  await expect(page.getByLabel("Yard, live")).toBeVisible();
});

test("live: a camera's state and detections follow the event stream", async ({ page, api }) => {
  await page.goto("/ui");
  await expect.poll(() => api.listening).toBe(true);
  // An event ahead of the camera list has no row to change: the app reads the
  // list again, and the fake's still says what it did.
  await expect(page.getByText("connection refused")).toBeVisible();
  const at = new Date().toISOString();
  api.emit({ kind: "camera_state", camera_id: YARD, state: "healthy", at });
  await expect(page.getByText("connection refused")).toBeHidden();

  // A server that restarts is found again, and told what was last heard.
  // What happened meanwhile then arrives, once.
  api.dropStreams();
  expect(api.listening).toBe(false);
  const dog = { id: "d", camera_id: YARD, occurred_at: at, label: "dog", confidence: 0.8 };
  api.emit({ kind: "detection", ...dog, bbox: [0, 0, 1, 1] });
  await expect(page.getByText("dog", { exact: true })).toBeVisible();
  const connections = api.received.filter((r) => r.path === "/api/events/stream");
  expect(connections.map((r) => r.lastEventId)).toEqual([undefined, "1"]);
});

test("live: a licence plate is shown with its text, one just read too", async ({ page, api }) => {
  await page.goto("/ui");
  await expect(page.getByText("AB12CDE", { exact: true })).toBeVisible();
  await expect.poll(() => api.listening).toBe(true);

  // The event leaves out what the plate says; only the stored row has it.
  const read = {
    id: "p",
    camera_id: YARD,
    occurred_at: new Date().toISOString(),
    label: "license_plate",
    confidence: 0.97,
    bbox: [0, 0, 1, 1],
  };
  api.detections.unshift({ ...read, plate: "XY34ZZZ" });
  api.emit({ kind: "detection", ...read });
  await expect(page.getByText("XY34ZZZ", { exact: true })).toBeVisible();
});

test("review: items leave the queue as they are reviewed", async ({ page, api }) => {
  await page.goto("/ui/review");
  const person = page.getByRole("listitem").filter({
    has: page.getByRole("heading", { name: "person" }),
  });
  await expect(person).toHaveCount(1);
  await expect(person.getByRole("img", { name: "person at Front door" })).toBeVisible();
  await settled(page);

  await person.getByRole("button", { name: "Bookmark" }).click();
  await expect(person.getByRole("button", { name: "Bookmark" })).toHaveAttribute(
    "aria-pressed",
    "true",
  );
  await person.getByRole("button", { name: "Reviewed" }).click();
  await expect(person.getByRole("button", { name: "Reviewed" })).toHaveAttribute(
    "aria-pressed",
    "true",
  );
  expect(api.last("PUT", `/api/review/${PERSON_ITEM}/reviewed`)?.csrf).toBe(true);

  await expect.poll(() => api.listening).toBe(true);
  const bicycle = reviewItem({ labels: ["bicycle"], ended_at: null });
  api.review.push({ item: bicycle });
  api.emit({ kind: "review_item", ...bicycle });
  await expect(page.getByRole("heading", { name: "bicycle" })).toBeVisible();

  await page.getByRole("button", { name: "Detections" }).click();
  await expect(page.getByText("Nothing left to review.")).toBeVisible();
  await page.getByRole("button", { name: "Alerts" }).click();
  await expect(page.getByRole("heading", { name: "car" })).toBeVisible();
  await page.getByRole("button", { name: "Mark all shown reviewed" }).click();
  await expect(page.getByText("Nothing left to review.")).toBeVisible();
  expect(api.review.every((entry) => entry.reviewed_at)).toBe(true);
});

test("review: marks outlast news of an item, which says nothing of them", async ({ page, api }) => {
  const [going, done] = [reviewItem({ ended_at: null }), reviewItem({ ended_at: null })];
  api.review = [{ item: { ...going } }, { item: { ...done }, reviewed_at: ago(1) }];
  await page.goto("/ui/review");
  const cards = page.getByRole("main").getByRole("listitem");
  await expect(cards).toHaveCount(1);
  await expect.poll(() => api.listening).toBe(true);
  for (const name of ["Bookmark", "Not real"]) {
    await cards.getByRole("button", { name }).click();
    await expect(cards.getByRole("button", { name })).toHaveAttribute("aria-pressed", "true");
  }

  // The one filtered out as reviewed stays so, though it is still going on.
  api.emit({ kind: "review_item", ...done, labels: ["person", "dog"] });
  api.emit({ kind: "review_item", ...going, labels: ["person", "cat"], ended_at: ago(0) });
  await expect(page.getByRole("heading", { name: "person, cat" })).toBeVisible();
  for (const name of ["Bookmark", "Not real"]) {
    await expect(cards.getByRole("button", { name })).toHaveAttribute("aria-pressed", "true");
  }
  // One that starts after them shows that the first was dealt with.
  const next = reviewItem({ labels: ["bicycle"], ended_at: null });
  api.review.push({ item: next });
  api.emit({ kind: "review_item", ...next });
  await expect(page.getByRole("heading", { name: "bicycle" })).toBeVisible();
  await expect(cards).toHaveCount(2);

  // Shown rather than missed when the server cannot say how it is marked.
  const search = "GET /api/review/search";
  api.refusals.set(search, [503, "the database is away"]);
  api.emit({ kind: "review_item", ...reviewItem({ labels: ["bus"], ended_at: null }) });
  await expect(page.getByRole("heading", { name: "bus" })).toBeVisible();
  api.refusals.delete(search);

  // News of an item that comes while the server is asked about it is not lost.
  const brief = reviewItem({ labels: ["bird"], started_at: ago(30), ended_at: null });
  api.review.push({ item: { ...brief } });
  let asked = false;
  let answer = () => {};
  const answered = new Promise<void>((resolve) => {
    answer = resolve;
  });
  await page.route("**/api/review/search?*", async (route) => {
    asked = true;
    await answered;
    await route.continue();
  });
  api.emit({ kind: "review_item", ...brief });
  await expect.poll(() => asked).toBe(true);
  api.emit({ kind: "review_item", ...brief, labels: ["bird", "cat"], ended_at: ago(20) });
  // Sent after it on the same stream, so shown after it was heard.
  api.emit({ kind: "alert", ...notification({ title: "Heard" }) });
  await expect(page.getByRole("link", { name: "Heard" })).toBeVisible();
  answer();
  await expect(page.getByRole("heading", { name: "bird, cat" })).toBeVisible();
});

test("review: a description is shown as a guess, and stays when its item changes", async ({
  page,
  api,
}) => {
  const going = reviewItem({ ended_at: null });
  api.review = [{ item: { ...going, description: "A person holding a parcel." } }];
  await page.goto("/ui/review");
  const text = page.getByText("A person holding a parcel. (described by a model, may be wrong)");
  await expect(text).toBeVisible();
  await expect.poll(() => api.listening).toBe(true);
  api.emit({ kind: "review_item", ...going, labels: ["person", "dog"] });
  await expect(page.getByRole("heading", { name: "person, dog" })).toBeVisible();
  await expect(text).toBeVisible();
  await settled(page);
});

test("review: an item's picture is shown once it is stored", async ({ page, api }) => {
  const going = reviewItem({ ended_at: null });
  api.review = [{ item: going }];
  api.pictured = false;
  await page.goto("/ui/review");
  await expect(page.getByText("No picture")).toBeVisible();
  await expect.poll(() => api.listening).toBe(true);
  api.pictured = true;
  api.emit({ kind: "review_item", ...going, ended_at: ago(0) });
  await expect(page.getByRole("img", { name: "person at Front door" })).toBeVisible();
});

test("review: a picture stored after the last news of its item is still found", async ({
  page,
  api,
}) => {
  await page.clock.install();
  api.review = [{ item: reviewItem({ ended_at: null }) }];
  api.pictured = false;
  await page.goto("/ui/review");
  await expect(page.getByText("No picture")).toBeVisible();
  api.pictured = true;
  await page.clock.runFor(10_000);
  await expect(page.getByRole("img", { name: "person at Front door" })).toBeVisible();
});

test("the identity provider signs in to the page that was asked for", async ({ page, api }) => {
  [api.oidc, api.localAccounts, api.signedIn] = [true, false, false];
  api.oidcFailure = "issuer_unavailable";
  await page.goto("/ui/exports");
  await settled(page);
  await expect(page.getByLabel("Password")).toBeHidden();
  const button = page.getByRole("button", { name: "Sign in with your identity provider" });
  await button.click();
  await expect(page.getByRole("alert")).toContainText("cannot be reached");
  await settled(page);
  expect(new URL(page.url()).search).toBe("");

  api.oidcFailure = null;
  await page.goto("/ui/exports");
  await button.click();
  await expect(page.getByRole("heading", { name: "Exports" })).toBeVisible();
  await page.reload();
  await expect(page.getByRole("heading", { name: "Exports" })).toBeVisible();
});

test("exports: the file and its signed manifest are downloaded", async ({ page, api }) => {
  api.exports = [
    {
      id: "e",
      camera_id: FRONT,
      from: ago(600),
      to: ago(500),
      status: "ready",
      size_bytes: 3,
      created_at: ago(400),
      download_url: "/api/exports/e/download",
      manifest_url: "/api/exports/e/manifest",
    },
  ];
  await page.goto("/ui/exports");
  const download = page.waitForEvent("download");
  await page.getByRole("link", { name: "Download" }).click();
  const file = await download;
  expect(file.suggestedFilename()).toMatch(/^Front door .*\.mp4$/);
  expect(await readFile(await file.path(), "utf8")).toBe("mp4");
  const signed = page.waitForEvent("download");
  await page.getByRole("link", { name: "Manifest" }).click();
  expect((await signed).suggestedFilename()).toMatch(/^Front door .*\.mp4\.manifest\.json$/);
  expect(await readFile(await (await signed).path(), "utf8")).toContain("signature");
});

test("search: finds items by what was in them, where and when", async ({ page, api }) => {
  await page.goto("/ui/search");
  await expect(page.getByRole("heading", { name: "car" })).toBeVisible();
  await page.getByLabel("Objects").fill("Person, dog");
  await page.getByLabel("Zones").fill("drive");
  await page.getByLabel("From").fill("2026-01-01T00:00");
  await page.getByLabel("Least certainty (%)").fill("50");
  await page.getByRole("combobox", { name: "Person" }).selectOption("Carol");
  await page.getByRole("checkbox", { name: "Front door" }).check();
  await page.getByRole("button", { name: "Search", exact: true }).click();
  await expect(page.getByRole("heading", { name: "car" })).toBeHidden();
  await expect(page.getByRole("heading", { name: "person" })).toBeVisible();
  const query = api.last("GET", "/api/review/search")?.query;
  expect(query?.getAll("label")).toEqual(["person", "dog"]);
  expect(query?.getAll("camera_id")).toEqual([FRONT]);
  expect(query?.get("min_score")).toBe("0.5");
  expect(query?.get("since")).toBe(new Date("2026-01-01T00:00").toISOString());
  await settled(page);
  await page.getByLabel("Marked").selectOption("Bookmarked");
  await page.getByRole("button", { name: "Search", exact: true }).click();
  await expect(page.getByText("Nothing matches.")).toBeVisible();
});

test("playback: scrubs the timeline and exports a part of it", async ({ page, api }) => {
  await page.goto(`/ui/playback/${FRONT}`);
  const bar = page.getByRole("slider", { name: "Playback position" });
  await expect(page.getByRole("list", { name: "What happened" })).toContainText("person");
  await settled(page);

  const now = async () => Number(await bar.getAttribute("aria-valuenow"));
  const [from, to] = await Promise.all(
    ["aria-valuemin", "aria-valuemax"].map(async (name) => Number(await bar.getAttribute(name))),
  );
  if (from === undefined || to === undefined) throw new Error("no range");
  await bar.press("End");
  await expect(page.getByText(/^No footage at/)).toBeVisible();
  // The last footage ends a minute before the window does.
  expect(Math.abs((await now()) - (to - 60_000))).toBeLessThan(2_000);
  await bar.press("ArrowLeft");
  await expect.poll(now).toBeLessThan(to - 60_000);

  const box = await bar.boundingBox();
  if (box === null) throw new Error("no timeline");
  const x = (instant: number) => box.x + (box.width * (instant - from)) / (to - from);
  // Pointing at a moment there is a preview of shows its frame.
  await page.mouse.move(x(to - 3 * 60_000), box.y + 40);
  await expect(page.locator(".preview image")).toHaveCount(1);
  await page.mouse.down();
  await page.mouse.move(x(to - 2 * 60_000), box.y + 40, { steps: 4 });
  await page.mouse.up();
  await expect(
    page.getByRole("status").filter({ hasText: / to .*,\s+(1 min|59 s)/ }),
  ).toBeVisible();

  await page.getByLabel("Speed").selectOption("60× timelapse");
  await page.getByRole("button", { name: "Export MP4" }).click();
  await expect(page.getByRole("heading", { name: "Exports" })).toBeVisible();
  const sent = api.last("POST", `/api/cameras/${FRONT}/exports`)?.body;
  expect(sent).toMatchObject({ timelapse: { speed: 60 } });

  const download = page.waitForEvent("download");
  await page.getByRole("link", { name: "Download" }).click();
  expect((await download).suggestedFilename()).toMatch(/^Front door .*\.mp4$/);
  await settled(page);
  await page.getByRole("button", { name: "Delete" }).click();
  await expect(page.getByText(/^No exports/)).toBeVisible();
});

test("cameras: lists them and groups them", async ({ page, api }) => {
  await page.goto("/ui/cameras");
  await expect(page.getByRole("link", { name: "Front door" })).toBeVisible();
  await page.getByRole("button", { name: "New group" }).click();
  await page.getByLabel("Group name").fill("Doors");
  await page.getByRole("checkbox", { name: "Front door" }).check();
  await settled(page);
  await page.getByRole("button", { name: "Save group" }).click();
  await expect(item(page, "Doors")).toContainText("Front door");
  expect(api.groups.at(-1)?.camera_ids).toEqual([FRONT]);
  page.on("dialog", (dialog) => void dialog.accept());
  await page.getByRole("button", { name: "Delete the group Doors" }).click();
  await expect(item(page, "Doors")).toHaveCount(0);
});

test("wizard: finds a camera, checks it and adds it", async ({ page, api }) => {
  await page.goto("/ui/cameras");
  await page.getByRole("link", { name: "Add camera" }).click();
  await page.getByRole("button", { name: "Search the network" }).click();
  await page.getByRole("button", { name: "Use the camera at 10.0.0.9" }).click();
  await expect(page.getByLabel("Name", { exact: true })).toHaveValue("Garage");
  await expect(page.getByLabel("RTSP URL")).toBeFocused();
  // As copied from the camera's own page, with its password in it.
  await page.getByLabel("RTSP URL").fill("rtsp://admin:s3cr%40t@10.0.0.9:554/main");
  await page.getByRole("button", { name: "Check camera" }).click();
  await expect(page.getByText("with something degraded")).toBeVisible();
  await expect(item(page, "The substream answers")).toContainText("substream missing");
  await settled(page);
  expect(api.last("POST", "/api/camera-checks")?.body).toEqual({
    url: "rtsp://10.0.0.9:554/main",
    substream_url: null,
    onvif_url: "http://10.0.0.9/onvif/device_service",
    transport: "tcp",
    credentials: { username: "admin", password: "s3cr@t" },
  });

  // What was checked is no longer what the form says.
  await page.getByLabel("Transport").selectOption("UDP");
  await expect(page.getByRole("button", { name: "Add camera" })).toBeHidden();
  await page.getByRole("button", { name: "Check camera" }).click();
  await page.getByRole("button", { name: "Add camera" }).click();
  await expect(page.getByRole("heading", { name: "Garage" })).toBeVisible();
  expect(api.last("POST", "/api/cameras")?.body).toMatchObject({
    transport: "udp",
    settings: { onvif_url: "http://10.0.0.9/onvif/device_service" },
  });
});

test("wizard: says why a camera could not be checked, and lets a failed one be added", async ({
  page,
  api,
}) => {
  await page.goto("/ui/cameras/new");
  await page.getByLabel("Name", { exact: true }).fill("Shed");
  await page.getByLabel("RTSP URL").fill("rtsp://shed.lan/main");
  api.refusals.set("POST /api/camera-checks", [409, "another camera is being checked"]);
  await page.getByRole("button", { name: "Check camera" }).click();
  await expect(page.getByRole("alert")).toHaveText("another camera is being checked");
  api.refusals.clear();
  api.check.verdict = "fail";
  await page.getByRole("button", { name: "Check camera" }).click();
  await expect(page.getByText("Falcon cannot record this camera.")).toBeVisible();
  await settled(page);
  await expect(page.getByRole("button", { name: "Add it anyway" })).toBeEnabled();
});

test("cameras: a name in use is refused in words, and another one is taken", async ({ page }) => {
  const taken = 'another camera is named "Front door"; choose another name';
  await page.goto("/ui/cameras/new");
  await page.getByLabel("Name", { exact: true }).fill("Front door");
  await page.getByLabel("RTSP URL").fill("rtsp://shed.lan/main");
  await page.getByRole("button", { name: "Check camera" }).click();
  await page.getByRole("button", { name: "Add camera" }).click();
  await expect(page.getByRole("alert")).toHaveText(taken);
  // The check still holds: only the name changes.
  await page.getByLabel("Name", { exact: true }).fill("Shed");
  await page.getByRole("button", { name: "Add camera" }).click();
  await expect(page.getByRole("heading", { name: "Shed" })).toBeVisible();

  await page.goto(`/ui/cameras/${YARD}/settings`);
  const form = page.locator("form").first();
  await form.getByLabel("Name", { exact: true }).fill("Front door");
  await form.getByRole("button", { name: "Save camera" }).click();
  await expect(form.getByRole("alert")).toHaveText(taken);
  await expect(form.getByText("Saved.")).toBeHidden();
  await form.getByLabel("Name", { exact: true }).fill("Yard");
  await form.getByRole("button", { name: "Save camera" }).click();
  await expect(form.getByText("Saved.")).toBeVisible();
});

test("camera: its live picture, health and a snapshot", async ({ page }) => {
  await page.goto(`/ui/cameras/${FRONT}`);
  await expect(page.getByLabel("Front door, live")).toBeVisible();
  await expect(page.getByText("14.9 fps")).toBeVisible();
  await page.getByRole("button", { name: "Take snapshot" }).click();
  await expect(page.getByRole("img", { name: "Snapshot of Front door" })).toBeVisible();
  await settled(page);
});

test("camera settings: change how it is reached and recorded, and remove it", async ({
  page,
  api,
}) => {
  await page.goto(`/ui/cameras/${FRONT}/settings`);
  const form = page.locator("form").first();
  await form.getByLabel("Name", { exact: true }).fill("Porch");
  await form.getByLabel("User name").fill("root");
  await form.getByLabel("Password").fill("pw");
  await form.getByRole("checkbox", { name: "Face recognition" }).uncheck();
  await form.getByRole("button", { name: "Save camera" }).click();
  await expect(form.getByText("Saved.")).toBeVisible();
  expect(api.last("PATCH", `/api/cameras/${FRONT}`)?.body).toMatchObject({
    name: "Porch",
    credentials: { username: "root", password: "pw" },
    settings: { face_enabled: false, detection_enabled: true },
  });

  await page.getByRole("combobox", { name: "Keep" }).selectOption("Motion");
  await page.getByLabel("Most footage").fill("2");
  await page.getByRole("button", { name: "Add a window" }).click();
  await settled(page);
  await page.getByRole("button", { name: "Save recording" }).click();
  await expect.poll(() => api.recording.mode).toBe("motion");
  expect(api.recording.quota_bytes).toBe(2 * 1024 ** 3);
  expect(api.recording.schedule.windows).toHaveLength(1);

  page.on("dialog", (dialog) => void dialog.accept());
  await page.getByRole("button", { name: "Remove camera" }).click();
  await expect(page.getByRole("heading", { name: "Cameras" })).toBeVisible();
  await expect(page.getByRole("link", { name: "Porch" })).toBeHidden();
});

test("zones and masks: drawn with a pointer, moved with the keyboard", async ({ page, api }) => {
  await page.goto(`/ui/cameras/${FRONT}/zones`);
  const overlay = page.getByRole("group", { name: "Front door: zones" });
  await overlay.scrollIntoViewIfNeeded();
  const box = await overlay.boundingBox();
  if (box === null) throw new Error("no picture");
  for (const [x, y] of [
    [0.7, 0.1],
    [0.9, 0.1],
    [0.8, 0.4],
    [0.7, 0.1],
  ] as const) {
    await overlay.click({ position: { x: box.width * x, y: box.height * y } });
  }
  await page.getByRole("group", { name: "zone-1" }).getByLabel("Name").fill("gate");
  await page.getByRole("group", { name: "gate" }).getByLabel("Only these objects").fill("person");
  const vertex = page.getByRole("button", { name: "Vertex 1 of drive" });
  await vertex.focus();
  await vertex.press("ArrowRight");
  await settled(page);

  await page.getByRole("button", { name: "Masks", exact: true }).click();
  await page.getByRole("button", { name: "Add a rectangle" }).click();
  await settled(page);
  await page.getByRole("button", { name: "Save zones and masks" }).click();
  await expect(page.getByText("Saved.")).toBeVisible();
  const front = api.cameras[0];
  expect(front?.zones.map((zone) => zone.name)).toEqual(["drive", "gate"]);
  expect(front?.zones[0]?.polygon[0]?.[0]).toBeCloseTo(0.11);
  expect(front?.zones[1]?.objects).toEqual(["person"]);
  expect(front?.zones[1]?.polygon).toHaveLength(3);
  expect(front?.masks[0]).toMatchObject({ name: "mask-1" });
});

test("alerts: arming, rules and channels", async ({ page, api }) => {
  await page.goto("/ui/alerts");
  await page.getByRole("button", { name: "Away" }).click();
  await expect(page.getByRole("button", { name: "Away" })).toHaveAttribute("aria-pressed", "true");
  await page.getByText(/^Schedule/).click();
  await page.getByRole("button", { name: "Add a change" }).click();
  await page.getByRole("button", { name: "Save schedule" }).click();
  await expect.poll(() => api.arming.schedule).toHaveLength(1);
  expect(api.arming.schedule[0]).toMatchObject({ minute: 480, mode: "away" });

  await page.getByRole("button", { name: "New rule" }).click();
  await page.getByLabel("Rule name").fill("People at night");
  await page.getByRole("checkbox", { name: "A camera goes offline" }).check();
  await page.getByLabel("Only these objects").fill("person");
  await settled(page);
  await page.getByRole("button", { name: "Save rule" }).click();
  await expect(item(page, "People at night")).toContainText("camera offline");
  expect(api.rules[0]).toMatchObject({
    triggers: ["review_item", "camera_offline"],
    labels: ["person"],
    arming_modes: ["away"],
  });
  await page.getByRole("button", { name: "On: People at night" }).click();
  await expect.poll(() => api.rules[0]?.enabled).toBe(false);

  await page.getByLabel("Channel name").fill("Home");
  await page.getByLabel("URL").fill("https://hooks.example/falcon");
  await page.getByRole("button", { name: "Add channel" }).click();
  await expect(page.getByText("whsec_shown_once")).toBeVisible();
  await page.getByRole("button", { name: "Send a test notification" }).click();
  await expect(page.getByRole("link", { name: "Test notification" })).toBeVisible();
  await settled(page);
});

test("alerts: turning a rule off or on changes nothing else of it", async ({ page, api }) => {
  // Made where the clocks are seven hours behind UTC.
  const quiet_hours = { start_minute: 1320, end_minute: 420, utc_offset_minutes: -420 };
  const hidden = { ...alertRule({ name: "Hidden" }, "h"), withheld_cameras: 1 };
  api.rules = [alertRule({ name: "Night", enabled: true, quiet_hours }, "n"), hidden];
  await page.goto("/ui/alerts");
  await page.getByRole("button", { name: "On: Night" }).click();
  await expect(page.getByRole("button", { name: "Off: Night" })).toBeVisible();
  expect(api.rules[0]?.quiet_hours).toEqual(quiet_hours);

  // The API cannot be sent what it withholds: this rule would widen from no camera to all.
  const asked: string[] = [];
  let agree = false;
  page.on("dialog", (dialog) => {
    asked.push(dialog.message());
    void (agree ? dialog.accept() : dialog.dismiss());
  });
  await page.getByRole("button", { name: "On: Hidden" }).click();
  await expect.poll(() => asked).toHaveLength(1);
  expect(asked[0]).toContain("every camera you may see");
  expect(api.last("PUT", "/api/alerts/rules/h")).toBeUndefined();
  agree = true;
  await page.getByRole("button", { name: "On: Hidden" }).click();
  await expect(page.getByRole("button", { name: "Off: Hidden" })).toBeVisible();
});

test("notifications: counted, shown as they come, and seen once opened", async ({ page, api }) => {
  await page.goto("/ui");
  await expect.poll(() => api.listening).toBe(true);
  const raised = notification();
  api.notifications = [raised];
  api.emit({ kind: "alert", ...raised });
  await expect(page.getByRole("link", { name: "Person at Front door" })).toBeVisible();
  await page.getByRole("button", { name: "Dismiss Person at Front door" }).click();
  await page.getByRole("link", { name: "Notifications, 1 new" }).click();
  await expect(item(page, "Person at Front door")).toContainText("person in drive");
  await expect(page.getByRole("link", { name: "Notifications", exact: true })).toBeVisible();
  await settled(page);
  await page.reload();
  await expect(page.getByRole("link", { name: "Notifications", exact: true })).toBeVisible();
  await page.getByRole("link", { name: "Person at Front door" }).click();
  await expect(page.getByRole("heading", { name: "Playback of Front door" })).toBeVisible();
});

test("users: accounts, roles and what each may see", async ({ page, api }) => {
  await page.goto("/ui/users");
  await page.getByRole("button", { name: "Edit the user bob" }).click();
  await expect(page.getByRole("checkbox", { name: "Front door" })).toBeChecked();
  await page.getByRole("checkbox", { name: "Outside (group)" }).check();
  await page.getByLabel("Role").first().selectOption({ value: "operator" });
  await settled(page);
  await page.getByRole("button", { name: "Save user" }).click();
  await expect(item(page, "bob")).toContainText("operator");
  expect(api.last("PUT", `/api/users/${BOB}/cameras`)?.body).toEqual({ camera_ids: [FRONT] });
  expect(api.last("PUT", `/api/users/${BOB}/camera-groups`)?.body).toEqual({
    group_ids: [api.groups[0]?.id],
  });

  await page.getByLabel("User name").fill("dave");
  await page.getByLabel("Password").fill("long enough");
  await page.getByRole("button", { name: "Add user" }).click();
  await expect(page.getByRole("heading", { name: "Edit dave" })).toBeVisible();
  page.on("dialog", (dialog) => void dialog.accept());
  await page.getByRole("button", { name: "Delete user" }).click();
  await expect(item(page, "dave")).toHaveCount(0);

  // Nobody locks themselves out here.
  await page.getByRole("button", { name: "Edit the user alice" }).click();
  await expect(page.getByRole("checkbox", { name: "May not sign in" })).toBeDisabled();
});

test("users: an account whose grants could not be read is not saved without them", async ({
  page,
  api,
}) => {
  const grants = `GET /api/users/${BOB}/camera-groups`;
  api.refusals.set(grants, [503, "the database is away"]);
  await page.goto("/ui/users");
  await page.getByRole("button", { name: "Edit the user bob" }).click();
  await expect(page.getByRole("alert")).toHaveText("the database is away");
  await expect(page.getByRole("button", { name: "Save user" })).toBeDisabled();
  await settled(page);

  api.refusals.delete(grants);
  await page.getByRole("button", { name: "Try again" }).click();
  await expect(page.getByRole("checkbox", { name: "Front door" })).toBeChecked();
  await page.getByRole("button", { name: "Save user" }).click();
  await expect(page.getByRole("heading", { name: "Edit bob" })).toBeHidden();
  expect(api.last("PUT", `/api/users/${BOB}/cameras`)?.body).toEqual({ camera_ids: [FRONT] });
});

test("system: storage, health and the audit log", async ({ page }) => {
  await page.goto("/ui/system");
  await expect(page.getByText("database: ok")).toBeVisible();
  await expect(page.getByText(/free of/)).toBeVisible();
  await expect(page.getByText(/full around/)).toBeVisible();
  await expect(page.getByText("camera.add")).toBeVisible();
  await expect(page.getByText("2 (1 min 5 s)").first()).toBeVisible();
  await settled(page);
});

test("settings: saved whole, and not over somebody else's", async ({ page, api }) => {
  await page.goto("/ui/settings");
  await page.getByLabel("analysis fps", { exact: true }).fill("7.5");
  await page.getByLabel("trigger classes").fill("alarm, speech");
  await expect(page.getByRole("heading", { name: "Licence plates" })).toBeVisible();
  await page.getByLabel("min confidence", { exact: true }).fill("0.8");
  await expect(page.getByRole("heading", { name: "Search in words" })).toBeVisible();
  await page.getByLabel("text model path").fill("models/other-text.onnx");
  await expect(page.getByRole("heading", { name: /^Descriptions of events/ })).toBeVisible();
  await page.getByLabel("vision model path").fill("models/other-vision.onnx");
  await settled(page);
  await page.getByRole("button", { name: "Save settings" }).click();
  await expect(page.getByText("Saved and running.")).toBeVisible();
  expect(api.settings.detection.analysis_fps).toBe(7.5);
  expect(api.settings.detection.confidence_threshold).toBe(0.45);
  expect(api.settings.audio.trigger_classes).toEqual(["alarm", "speech"]);
  expect(api.settings.plates.min_confidence).toBe(0.8);
  expect(api.settings.search.text_model_path).toBe("models/other-text.onnx");
  expect(api.settings.descriptions.vision_model_path).toBe("models/other-vision.onnx");

  api.settings.revision++;
  await page.getByRole("button", { name: "Save settings" }).click();
  await expect(page.getByRole("alert")).toContainText("changed since they were read");
  await page.getByRole("button", { name: "Read them again" }).click();
  await page.getByRole("button", { name: "Save settings" }).click();
  await expect(page.getByText("Saved and running.")).toBeVisible();
});

test("account: password, sessions and tokens", async ({ page, api }) => {
  await page.goto("/ui/account");
  await page.getByLabel("Current password").fill(PASSWORD);
  await page.getByLabel("New password").fill("another long one");
  await page.getByRole("button", { name: "Change password" }).click();
  await expect(page.getByText("Changed.")).toBeVisible();
  await page.getByRole("main").getByRole("button", { name: "Sign out" }).click();
  await expect.poll(() => api.sessions).toHaveLength(1);
  await page.getByLabel("Token name").fill("ha");
  await page.getByRole("combobox", { name: "May" }).selectOption("operate");
  await page.getByRole("button", { name: "Create token" }).click();
  await expect(page.getByText("falcon_secret")).toBeVisible();
  expect(api.tokens[0]?.scopes).toEqual(["view", "operate"]);
  await settled(page);
  await page.getByRole("button", { name: "Revoke the token ha" }).click();
  await expect(page.getByText("No tokens.")).toBeVisible();
});

test("faces: who is known, and naming who is not", async ({ page, api }) => {
  await page.goto("/ui/faces");
  await expect(page.getByText("82% alike")).toBeVisible();
  await page.getByRole("checkbox", { name: /Front door/ }).check();
  await page.getByLabel("named").fill("Erin");
  await settled(page);
  await page.getByRole("button", { name: "Enroll 1" }).click();
  await expect(item(page, "Erin").first()).toBeVisible();

  await page.getByRole("button", { name: "Rename Carol" }).click();
  await page.getByLabel("New name").fill("Caroline");
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByRole("button", { name: "Rename Caroline" })).toBeVisible();

  const enroll = page.locator("form").filter({ hasText: "Enroll from photos" });
  await enroll.getByLabel("Name").fill("Frank");
  const photo = { name: "frank.jpg", mimeType: "image/jpeg", buffer: Buffer.from("photo") };
  await enroll.getByLabel("Photos").setInputFiles(photo);
  await enroll.getByRole("button", { name: "Enroll" }).click();
  await expect(enroll.getByText("Enrolled.")).toBeVisible();
  expect(api.last("POST", "/api/faces/enrollments")?.body).toEqual({
    name: "Frank",
    photos: [Buffer.from("photo").toString("base64")],
  });
});

test("faces: a match the list already has is shown once", async ({ page, api }) => {
  await page.goto("/ui/faces");
  await expect(page.getByText("82% alike")).toHaveCount(1);
  await expect.poll(() => api.listening).toBe(true);
  const [match] = api.matches;
  if (match === undefined) throw new Error("no match");
  api.emit({ kind: "face_match", ...match });
  api.emit({ kind: "face_match", ...match, id: "another", similarity: 0.7 });
  await expect(page.getByText("70% alike")).toBeVisible();
  await expect(page.getByText("82% alike")).toHaveCount(1);
});

test("a viewer is offered only what a viewer may do", async ({ page, api }) => {
  api.me = { ...api.me, id: BOB, username: "bob", role: "viewer", permissions: ["view"] };
  await page.goto("/ui/cameras");
  await expect(page.getByRole("link", { name: "Front door" })).toBeVisible();
  await expect(page.getByRole("link", { name: "Add camera" })).toBeHidden();
  const menu = page.getByRole("button", { name: "Menu" });
  if (await menu.isVisible()) await menu.click();
  const nav = page.getByRole("navigation", { name: "Main" });
  await expect(nav.getByRole("link", { name: "Alerts" })).toBeVisible();
  await expect(nav.getByRole("link", { name: "Users" })).toBeHidden();
  await expect(nav.getByRole("link", { name: "Settings" })).toBeHidden();
  await settled(page);
  await nav.getByRole("link", { name: "Alerts" }).click();
  await expect(page.getByRole("button", { name: "Away" })).toBeDisabled();
  await expect(page.getByLabel("Kind").getByRole("option")).toHaveText(["UnifiedPush"]);
  for (const name of ["Phone", "Tablet"]) {
    await page.getByLabel("Channel name").fill(name);
    await page.getByLabel("URL").fill("https://push.example/up");
    await page.getByRole("button", { name: "Add channel" }).click();
    await expect(item(page, name)).toContainText("UnifiedPush");
  }
});
