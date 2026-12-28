// Alerts while the app is closed (adr/0094). The browser under test has no push
// service behind it, so its subscription is a stand-in; the service worker and
// what it shows are the real ones.
import type { Page } from "playwright/test";

import { expect, settled, test } from "./fixtures";

/** The service worker's globals, and what `shown` it was asked to show. */
interface Scope {
  registration: ServiceWorkerRegistration;
  shown: ({ title: string } & NotificationOptions)[];
}

const ENDPOINT = "https://web.push.apple.com/abc";

/** Stand in for the push service, and for the user's answer to being asked. */
async function pushService(page: Page, answer: NotificationPermission): Promise<void> {
  await page.addInitScript(
    ([endpoint, permission]) => {
      const KEY = "e2e.subscribed";
      const made = {
        endpoint,
        toJSON: () => ({ endpoint, keys: { p256dh: "BCVx", auth: "BTBZ" } }),
        unsubscribe: async () => {
          localStorage.removeItem(KEY);
          return true;
        },
      };
      Object.assign(PushManager.prototype, {
        getSubscription: async () => (localStorage.getItem(KEY) === null ? null : made),
        subscribe: async (options: PushSubscriptionOptionsInit) => {
          localStorage.setItem(KEY, String(options.applicationServerKey));
          return made;
        },
      });
      Notification.requestPermission = async () => permission;
      Object.defineProperty(Notification, "permission", {
        get: () => (permission === "denied" ? "denied" : "default"),
      });
    },
    [ENDPOINT, answer] as const,
  );
}

const installed = (page: Page) =>
  page.evaluate(async () => {
    await navigator.serviceWorker.ready;
  });

test("a device is alerted from one button, and no more once signed out", async ({ page, api }) => {
  await pushService(page, "granted");
  await page.goto("/ui/alerts");
  await installed(page);
  await page.reload();
  await page.getByRole("button", { name: "Alert this device" }).click();
  await expect(page.getByText("This device is alerted")).toBeVisible();
  expect(api.last("POST", "/api/alerts/channels")?.body).toMatchObject({
    kind: "web_push",
    url: ENDPOINT,
    keys: { p256dh: "BCVx", auth: "BTBZ" },
  });
  expect(await page.evaluate(() => localStorage.getItem("e2e.subscribed"))).toBe(
    "BP4z9KsN6nGRTbVYI",
  );
  // The address is a secret of sorts, and says nothing to the user.
  await expect(page.getByText("web.push.apple.com")).toBeVisible();
  await expect(page.getByText(ENDPOINT)).toBeHidden();

  await page.getByRole("button", { name: "Tell me when a camera or the storage fails" }).click();
  await expect(page.getByText("No rule does.")).toBeHidden();
  expect(api.rules[0]).toMatchObject({
    name: "Faults",
    faults_follow_arming: false,
  });
  expect(api.rules[0]?.triggers).toContain("camera_offline");
  await settled(page);

  await page.getByRole("button", { name: "Turn off" }).click();
  await expect(page.getByRole("button", { name: "Alert this device" })).toBeVisible();
  expect(api.channels).toEqual([]);

  await page.getByRole("button", { name: "Alert this device" }).click();
  await expect(page.getByText("This device is alerted")).toBeVisible();
  const menu = page.getByRole("button", { name: "Menu" });
  if (await menu.isVisible()) await menu.click();
  await page.getByRole("button", { name: "Sign out" }).click();
  await expect.poll(() => api.channels).toEqual([]);
  expect(await page.evaluate(() => localStorage.getItem("e2e.subscribed"))).toBeNull();
});

test("a refusal is explained", async ({ page }) => {
  await pushService(page, "denied");
  await page.goto("/ui/alerts");
  await installed(page);
  await page.reload();
  await expect(page.getByText("This browser blocks notifications")).toBeVisible();
  await settled(page);
});

test("a push is shown, and a tap leads to its footage", async ({ page, context, api }) => {
  await page.goto("/ui");
  await installed(page);
  // The browser's own delivery to the worker, as after a push service's.
  const devtools = await context.newCDPSession(page);
  const registered = new Promise<string>((found) => {
    devtools.on("ServiceWorker.workerRegistrationUpdated", ({ registrations }) => {
      const [first] = registrations;
      if (first !== undefined) found(first.registrationId);
    });
  });
  await devtools.send("ServiceWorker.enable");
  const registrationId = await registered;
  const push = (data: string) =>
    devtools.send("ServiceWorker.deliverPushMessage", {
      origin: api.url,
      registrationId,
      data,
    });

  // A browser without a screen shows no notifications: what it was asked to
  // show is kept instead.
  const [worker] = context.serviceWorkers();
  if (worker === undefined) throw new Error("no service worker");
  await worker.evaluate(() => {
    const scope = globalThis as unknown as Scope;
    scope.shown = [];
    scope.registration.showNotification = async (title, options) => {
      scope.shown.push({ title, ...options });
    };
  });
  const shown = () => worker.evaluate(() => (globalThis as unknown as Scope).shown);
  const navigate = `${api.url}/ui/notifications`;
  const notification = {
    title: "Person at Front",
    body: "Porch",
    tag: "n1",
    navigate,
  };
  await push(
    JSON.stringify({
      web_push: 8030,
      notification: { ...notification, silent: true },
    }),
  );
  await expect.poll(shown).toHaveLength(1);
  expect((await shown())[0]).toMatchObject({
    title: "Person at Front",
    body: "Porch",
    tag: "n1",
    silent: true,
    data: { navigate },
  });
  // Whatever arrives has to be shown, or the browser takes the permission away.
  await push("not JSON");
  await expect.poll(async () => (await shown())[1]?.title).toBe("Falcon");

  const tap = (to: string) =>
    worker.evaluate((navigate) => {
      const event = new Event("notificationclick");
      const notification = { close: () => {}, data: { navigate } };
      Object.assign(event, { notification, waitUntil: () => {} });
      globalThis.dispatchEvent(event);
    }, to);
  await tap(navigate);
  await expect(page).toHaveURL(navigate);
  // Nowhere but in the app, whatever a message says.
  await tap("https://example.com/ui/notifications");
  await expect(page).toHaveURL(`${api.url}/ui`);
});
