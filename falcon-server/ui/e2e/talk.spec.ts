// Push-to-talk in Chromium with its fake microphone: that the browser gives
// the microphone and takes it back, and what is sent to the camera.
import { fileURLToPath } from "node:url";

import type { Page } from "playwright/test";
import { build } from "vite";

import { FRONT, type FakeApi } from "./fake-api";
import { expect, settled, test } from "./fixtures";

const INSECURE = "falcon.test";
test.use({
  launchOptions: {
    args: [
      "--use-fake-device-for-media-stream",
      // The headless shell cannot ask for the microphone: this allows it.
      "--use-fake-ui-for-media-stream",
      `--host-resolver-rules=MAP ${INSECURE} 127.0.0.1`,
    ],
  },
});

const TALK = `/api/cameras/${FRONT}/talk`;
const BY_PRESS = "Press once to start and again to send";
const talkButton = (page: Page) => page.getByRole("button", { name: "Hold to talk" });
const status = (page: Page) => page.getByRole("region", { name: "Talk" }).getByRole("status");
const sent = (api: FakeApi) => api.received.filter((r) => r.path === TALK);

/** What the page has of the microphones it was given. */
interface Given {
  given: MediaStreamTrack[];
  /** Hold the next one back until `give`. */
  wait?: Promise<void>;
  give?: () => void;
}

/** Whether a microphone was given, and whether one is on. */
const microphones = (page: Page) =>
  page.evaluate(() => {
    const { given } = globalThis as unknown as Given;
    return { given: given.length, on: given.filter((t) => t.readyState === "live").length };
  });
const off = (page: Page, given = 1) =>
  expect.poll(() => microphones(page)).toEqual({ given, on: 0 });
const recording = async (page: Page) => {
  await expect(status(page)).toContainText("Recording");
  expect((await microphones(page)).on).toBe(1);
};

async function open(page: Page, api: FakeApi) {
  const front = api.cameras.find((c) => c.id === FRONT);
  if (front) front.settings.talkback_enabled = true;
  await page.addInitScript(() => {
    const page = globalThis as unknown as Given;
    page.given = [];
    if (navigator.mediaDevices === undefined) return;
    const ask = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
    navigator.mediaDevices.getUserMedia = async (wanted) => {
      await page.wait;
      const stream = await ask(wanted);
      page.given.push(...stream.getTracks());
      return stream;
    };
  });
  await page.goto(`/ui/cameras/${FRONT}`);
  await expect(talkButton(page)).toBeVisible();
}

/** Hold the next microphone back until `give`. */
const holdBack = (page: Page) =>
  page.evaluate(() => {
    const page = globalThis as unknown as Given;
    page.wait = new Promise((resolve) => {
      page.give = resolve;
    });
  });
const give = (page: Page) => page.evaluate(() => (globalThis as unknown as Given).give?.());

/** Press the mouse on the button. */
async function grab(page: Page) {
  await talkButton(page).scrollIntoViewIfNeeded();
  await talkButton(page).hover();
  await page.mouse.down();
}

test("hold, speak and let go: the camera is sent what was said", async ({ page, api }) => {
  await open(page, api);
  await settled(page);
  await grab(page);
  await recording(page);
  await settled(page);
  await page.waitForTimeout(1_000);
  expect(sent(api)).toEqual([]);
  await page.mouse.up();
  await expect(status(page)).toHaveText("Sent.");
  await off(page);
  // The fake takes only what the server takes.
  const [talk] = sent(api);
  expect(talk?.contentType).toBe("audio/wav");
  const wav = talk?.body as Buffer;
  const seconds = (wav.length - 44) / 16_000;
  expect(seconds).toBeGreaterThan(0.5);
  // The fake microphone beeps.
  let loudest = 0;
  for (let at = 44; at < wav.length; at += 2) loudest = Math.max(loudest, wav.readInt16LE(at));
  expect(loudest).toBeGreaterThan(500);
});

test("held by a finger: no menu, no selection, no scrolling", async ({ page, api, isMobile }) => {
  test.skip(!isMobile, "a finger needs a touch screen");
  await open(page, api);
  const button = talkButton(page);
  await button.scrollIntoViewIfNeeded();
  expect(
    await button.evaluate((element) => {
      const { userSelect, touchAction } = getComputedStyle(element);
      const menu = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
      return [userSelect, touchAction, element.dispatchEvent(menu)];
    }),
  ).toEqual(["none", "none", false]);

  const box = await button.boundingBox();
  if (box === null) throw new Error("no button");
  const finger = { x: box.x + box.width / 2, y: box.y + box.height / 2 };
  const touch = await page.context().newCDPSession(page);
  const send = (type: "touchStart" | "touchEnd" | "touchCancel") =>
    touch.send("Input.dispatchTouchEvent", {
      type,
      touchPoints: type === "touchStart" ? [finger] : [],
    });
  await send("touchStart");
  await recording(page);
  await page.waitForTimeout(1_000);
  await send("touchEnd");
  await expect(status(page)).toHaveText("Sent.");
  await off(page);

  await send("touchStart");
  await recording(page);
  await send("touchCancel");
  await expect(status(page)).toContainText("interrupted");
  await off(page, 2);
  expect(sent(api)).toHaveLength(1);
});

for (const key of ["Space", "Enter"]) {
  test(`held with ${key}: its repeats are not presses`, async ({ page, api }) => {
    await open(page, api);
    await talkButton(page).focus();
    await page.keyboard.down(key);
    await recording(page);
    for (let i = 0; i < 5; i++) await page.keyboard.down(key);
    await page.waitForTimeout(700);
    await recording(page);
    await page.keyboard.up(key);
    await expect(status(page)).toHaveText("Sent.");
    await off(page);
    expect(sent(api)).toHaveLength(1);
  });
}

test("without holding: one press starts, another sends, and it can be discarded", async ({
  page,
  api,
}) => {
  await open(page, api);
  // What assistive technology does to a button.
  await talkButton(page).dispatchEvent("click", { detail: 0 });
  await expect(status(page)).toContainText(BY_PRESS);
  expect((await microphones(page)).given).toBe(0);

  await page.getByLabel(BY_PRESS).check();
  const start = page.getByRole("button", { name: "Start talking" });
  await start.focus();
  await page.keyboard.down("Enter");
  for (let i = 0; i < 5; i++) await page.keyboard.down("Enter");
  await page.keyboard.up("Enter");
  await recording(page);
  await settled(page);
  await page.waitForTimeout(700);
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(status(page)).toHaveText("Sent.");
  await off(page);

  await start.click();
  await recording(page);
  await page.getByRole("button", { name: "Discard" }).click();
  await expect(status(page)).toHaveText("Discarded. Nothing was sent.");
  await off(page, 2);
  await expect(start).toBeFocused();
  expect(sent(api)).toHaveLength(1);
});

const hide = (page: Page) =>
  page.evaluate(() => {
    Object.defineProperty(document, "hidden", { configurable: true, value: true });
    document.dispatchEvent(new Event("visibilitychange"));
  });
const blurWindow = (page: Page) => page.evaluate(() => window.dispatchEvent(new Event("blur")));
const interruptions: [string, (page: Page) => Promise<unknown>][] = [
  ["the tab is hidden", hide],
  ["the window loses the focus", blurWindow],
  ["the button loses the focus", (page) => talkButton(page).blur()],
  ["Escape is pressed", (page) => page.keyboard.press("Escape")],
  [
    "it is let go away from the button",
    async (page) => {
      await page.mouse.move(2, 2);
      await page.mouse.up();
    },
  ],
];
for (const [when, interrupt] of interruptions) {
  test(`nothing is sent when ${when}`, async ({ page, api }) => {
    await open(page, api);
    await grab(page);
    await recording(page);
    await page.waitForTimeout(700);
    await interrupt(page);
    await off(page);
    await expect(status(page)).toContainText("Nothing was sent");
    await page.mouse.up();
    await expect(status(page)).toContainText("Nothing was sent");
    expect(sent(api)).toEqual([]);
  });
}

test("without holding: nothing is kept to be sent when the window loses the focus", async ({
  page,
  api,
}) => {
  await page.clock.install();
  await open(page, api);
  await page.getByLabel(BY_PRESS).check();
  await page.getByRole("button", { name: "Start talking" }).click();
  await recording(page);
  await page.clock.fastForward(30_000);
  await expect(status(page)).toContainText("30 seconds is the most");
  await blurWindow(page);
  await expect(status(page)).toContainText("Nothing was sent");
  await expect(page.getByRole("button", { name: "Start talking" })).toBeVisible();
  expect(sent(api)).toEqual([]);
});

test("without holding: the browser's question and Discard may take the focus", async ({
  page,
  api,
}) => {
  await open(page, api);
  await holdBack(page);
  await page.getByLabel(BY_PRESS).check();
  await page.getByRole("button", { name: "Start talking" }).click();
  await expect(status(page)).toContainText("Waiting for the microphone");
  await blurWindow(page);
  await give(page);
  await recording(page);

  await page.keyboard.press("Tab");
  await expect(page.getByRole("button", { name: "Discard" })).toBeFocused();
  await recording(page);
  await page.waitForTimeout(700);
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(status(page)).toHaveText("Sent.");
  expect(sent(api)).toHaveLength(1);
});

test("without holding: a recording ends when the window loses the focus", async ({ page, api }) => {
  await open(page, api);
  await page.getByLabel(BY_PRESS).check();
  await page.getByRole("button", { name: "Start talking" }).click();
  await recording(page);
  await page.waitForTimeout(700);
  await blurWindow(page);
  await expect(status(page)).toContainText("Nothing was sent");
  await off(page);
  expect(sent(api)).toEqual([]);
});

test("leaving the page switches the microphone off", async ({ page, api }) => {
  await open(page, api);
  await page.getByLabel(BY_PRESS).check();
  await page.getByRole("button", { name: "Start talking" }).click();
  await recording(page);
  await page.getByRole("link", { name: "Playback" }).last().click();
  await expect(page.getByRole("heading", { name: "Talk" })).toBeHidden();
  await off(page);
  expect(sent(api)).toEqual([]);
});

const departures: [string, (page: Page) => Promise<unknown>][] = [
  ["another screen", (page) => page.getByRole("link", { name: "Playback" }).last().click()],
  // The browser itself closes the requests of a page it unloads, but not
  // those of one it keeps to go back to.
  ["another site", (page) => page.evaluate(() => window.dispatchEvent(new Event("pagehide")))],
];
for (const [where, leave] of departures) {
  test(`leaving for ${where} stops a talk being sent`, async ({ page, api }) => {
    await open(page, api);
    api.played = new Promise(() => {});
    await grab(page);
    await recording(page);
    await page.waitForTimeout(700);
    await page.mouse.up();
    await expect.poll(() => sent(api)).toHaveLength(1);
    expect(sent(api)[0]?.abandoned).toBe(false);
    await leave(page);
    await expect.poll(() => sent(api)[0]?.abandoned).toBe(true);
  });
}

for (const [where, side] of [
  ["above and left of", -1],
  ["below and right of", 1],
] as const) {
  test(`let go a little ${where} the button, it is sent`, async ({ page, api }) => {
    await open(page, api);
    // Room on every side of it.
    await talkButton(page).evaluate((button) => button.scrollIntoView({ block: "center" }));
    await grab(page);
    await recording(page);
    await page.waitForTimeout(700);
    const box = await talkButton(page).boundingBox();
    if (box === null) throw new Error("no button");
    const [x, y] = side < 0 ? [box.x, box.y] : [box.x + box.width, box.y + box.height];
    await page.mouse.move(x + 20 * side, y + 20 * side);
    await page.mouse.up();
    await expect(status(page)).toHaveText("Sent.");
    expect(sent(api)).toHaveLength(1);
  });
}

test("after 30 seconds the microphone is off, and letting go sends", async ({ page, api }) => {
  await page.clock.install();
  await open(page, api);
  await grab(page);
  await recording(page);
  await page.waitForTimeout(700);
  await page.clock.fastForward(30_000);
  await expect(status(page)).toContainText("30 seconds is the most");
  await off(page);
  await settled(page);
  expect(sent(api)).toEqual([]);
  await page.mouse.up();
  await expect(status(page)).toHaveText("Sent.");
  expect(sent(api)).toHaveLength(1);
});

test("a slip sends nothing and says why", async ({ page, api }) => {
  await page.clock.install();
  await open(page, api);
  // However slow the machine, no time passes for the page.
  await page.clock.pauseAt(Date.now() + 60_000);
  await grab(page);
  await recording(page);
  await page.mouse.up();
  await expect(status(page)).toContainText("Too short");
  await off(page);
  expect(sent(api)).toEqual([]);
});

test("let go before the microphone was allowed, nothing is recorded", async ({ page, api }) => {
  await open(page, api);
  await holdBack(page);
  await grab(page);
  await expect(status(page)).toContainText("Waiting for the microphone");
  await page.mouse.up();
  await expect(status(page)).toContainText("not ready yet");
  await give(page);
  await off(page);
  await expect(status(page)).toContainText("not ready yet");
  expect(sent(api)).toEqual([]);
});

test("stopping closes the request, and the button works again", async ({ page, api }) => {
  await open(page, api);
  api.played = new Promise(() => {});
  await grab(page);
  await recording(page);
  await page.waitForTimeout(700);
  await page.mouse.up();
  await expect(status(page)).toContainText("Sending to Front door");
  await expect.poll(() => sent(api)).toHaveLength(1);
  await settled(page);
  await page.getByRole("button", { name: "Stop" }).click();
  await expect(status(page)).toHaveText("Stopped.");
  await expect.poll(() => sent(api)[0]?.abandoned).toBe(true);
  await expect(talkButton(page)).toBeFocused();

  api.played = Promise.resolve();
  await grab(page);
  await recording(page);
  await page.waitForTimeout(700);
  await page.mouse.up();
  await expect(status(page)).toHaveText("Sent.");
  await off(page, 2);
});

test("a refusal by the server is said in words", async ({ page, api }) => {
  await open(page, api);
  api.refusals.set(`POST ${TALK}`, [503, "the camera did not take the call"]);
  await grab(page);
  await recording(page);
  await page.waitForTimeout(700);
  await page.mouse.up();
  await expect(page.getByRole("alert")).toHaveText(
    "The camera did not take the call. Check that the camera is online, then try again.",
  );
  await settled(page);
  await off(page);
});

test("a refused microphone is said in words", async ({ page, api }) => {
  await open(page, api);
  // The fake microphone is never refused.
  await page.evaluate(() => {
    const refusal = Promise.reject(new DOMException("Permission denied", "NotAllowedError"));
    refusal.catch(() => {});
    (globalThis as unknown as Given).wait = refusal;
  });
  await grab(page);
  await expect(page.getByRole("alert")).toContainText("The browser refused the microphone");
  await page.mouse.up();
  await settled(page);
  expect(await microphones(page)).toEqual({ given: 0, on: 0 });
});

test("over plain HTTP the page asks for HTTPS", async ({ page, api }) => {
  await open(page, api);
  await page.goto(`${api.url.replace("127.0.0.1", INSECURE)}/ui/cameras/${FRONT}`);
  await grab(page);
  await expect(page.getByRole("alert")).toContainText("https://");
  await page.mouse.up();
});

test("only offered where the camera and the account allow it", async ({ page, api }) => {
  const heading = page.getByRole("heading", { name: "Talk" });
  await page.goto(`/ui/cameras/${FRONT}/settings`);
  await page.getByLabel("Talk-back (untested on real cameras)").check();
  await page.getByRole("button", { name: "Save camera" }).click();
  await expect(page.getByText("Saved.")).toBeVisible();
  expect(api.last("PATCH", `/api/cameras/${FRONT}`)?.body).toMatchObject({
    settings: { talkback_enabled: true },
  });
  await page.getByRole("link", { name: "Back to the camera" }).click();
  await expect(heading).toBeVisible();

  api.me = { ...api.me, role: "viewer", permissions: ["view"] };
  await page.reload();
  await expect(page.getByLabel("Front door, live")).toBeVisible();
  await expect(heading).toBeHidden();

  api.me = { ...api.me, role: "operator", permissions: ["view", "operate"] };
  for (const front of api.cameras) front.settings.talkback_enabled = false;
  await page.reload();
  await expect(page.getByLabel("Front door, live")).toBeVisible();
  await expect(heading).toBeHidden();
});

/** How loud `hz` is in 16-bit samples at 8 kHz, from 0 to 1. */
function level(samples: Int16Array, hz: number): number {
  let [re, im] = [0, 0];
  for (const [n, sample] of samples.entries()) {
    const angle = (2 * Math.PI * hz * n) / 8_000;
    re += (sample / 32_767) * Math.cos(angle);
    im += (sample / 32_767) * Math.sin(angle);
  }
  return (2 * Math.hypot(re, im)) / samples.length;
}

for (const rate of [44_100, 48_000]) {
  test(`a recording at ${rate} Hz is filtered to 8 kHz, and cut at 30 seconds`, async ({
    page,
  }) => {
    // The module itself: the page has no way to hand it a recording.
    const built = await build({
      configFile: false,
      logLevel: "silent",
      build: {
        write: false,
        lib: {
          entry: fileURLToPath(new URL("../src/lib/talk.ts", import.meta.url)),
          formats: ["es"],
          fileName: "talk",
        },
      },
    });
    const output = Array.isArray(built) ? built[0]?.output : "output" in built ? built.output : [];
    const body = output?.[0]?.code;
    await page.route("**/talk-module.js", (route) =>
      route.fulfill({ contentType: "text/javascript", body }),
    );
    await page.goto("/ui");
    const [convertedTo, base64] = await page.evaluate(async (rate) => {
      const { toSpeech } = (await import(`${location.origin}/talk-module.js`)) as {
        toSpeech(audio: Blob): Promise<ArrayBuffer>;
      };
      // 31 seconds of a tone 8 kHz carries, and of one that would fold back
      // to 2 kHz were it not filtered out.
      const count = 31 * rate;
      const file = new DataView(new ArrayBuffer(44 + 2 * count));
      const words = [0x52494646, 0, 0x57415645, 0x666d7420];
      for (const [i, word] of words.entries()) file.setUint32(i * 4, word);
      file.setUint32(4, 36 + 2 * count, true);
      file.setUint32(16, 16, true);
      file.setUint16(20, 1, true);
      file.setUint16(22, 1, true);
      file.setUint32(24, rate, true);
      file.setUint32(28, 2 * rate, true);
      file.setUint16(32, 2, true);
      file.setUint16(34, 16, true);
      file.setUint32(36, 0x64617461);
      file.setUint32(40, 2 * count, true);
      for (let i = 0; i < count; i++) {
        const tone = (hz: number) => 0.45 * Math.sin((2 * Math.PI * hz * i) / rate);
        file.setInt16(44 + 2 * i, 32_767 * (tone(1_000) + tone(6_000)), true);
      }
      const speech = new Uint8Array(await toSpeech(new Blob([file])));
      let text = "";
      for (let i = 44; i < 44 + 16_000; i++) text += String.fromCharCode(speech[i] ?? 0);
      return [speech.length, btoa(text)] as const;
    }, rate);
    expect(convertedTo).toBe(44 + 30 * 16_000);
    const second = Buffer.from(base64, "base64");
    const samples = Int16Array.from({ length: 8_000 }, (_, i) => second.readInt16LE(i * 2));
    expect(level(samples, 1_000)).toBeGreaterThan(0.4);
    expect(level(samples, 1_000)).toBeLessThan(0.5);
    // A twentieth of the 0.45 it had: Chromium's filter is a short one.
    expect(level(samples, 2_000)).toBeLessThan(0.0225);
  });
}
