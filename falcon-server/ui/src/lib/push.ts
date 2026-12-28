// Alerts on this device while the app is closed (adr/0094): the browser's push
// subscription, and the channel that has the server send to it.
import { api, ok, type Schemas } from "./api";

type Channel = Schemas["AlertChannel"];

/** What can be done about alerts here. */
export type PushState =
  /** They come. */
  | "on"
  | "off"
  /** An iPhone or iPad gives them only to an app on the Home Screen. */
  | "install"
  /** The user, or the browser for them, said no; only its settings undo that. */
  | "denied"
  | "unsupported";

const registration = () => navigator.serviceWorker?.getRegistration("/ui");

async function subscription(): Promise<PushSubscription | null> {
  const found = await registration();
  return (await found?.pushManager?.getSubscription()) ?? null;
}

/** An iPhone or iPad; the latter gives itself out for a Mac with a touchscreen. */
export const isApplePhone = (agent: string, touchPoints: number): boolean =>
  /iPhone|iPad|iPod/.test(agent) || (agent.includes("Macintosh") && touchPoints > 1);

/** What this device is called in the list of channels. */
export function deviceName(agent: string, touchPoints: number): string {
  if (agent.includes("iPhone")) return "iPhone";
  if (isApplePhone(agent, touchPoints)) return "iPad";
  const system = ["Android", "Windows", "Macintosh", "Linux"].find((name) => agent.includes(name));
  return system === "Macintosh" ? "Mac" : (system ?? "Browser");
}

export async function pushState(channels: Channel[]): Promise<PushState> {
  const possible = "PushManager" in window && "Notification" in window;
  if (!possible || (await registration()) === undefined) {
    return isApplePhone(navigator.userAgent, navigator.maxTouchPoints) ? "install" : "unsupported";
  }
  if (Notification.permission === "denied") return "denied";
  const mine = await subscription();
  return mine !== null && channels.some((channel) => channel.url === mine.endpoint) ? "on" : "off";
}

/** Subscribe this device. To be called from a click, or the browser will not ask. */
export async function turnOnPush(): Promise<void> {
  // Before anything is waited for: Safari forgets the click.
  if ((await Notification.requestPermission()) !== "granted") {
    throw new Error("Notifications are not allowed for this app.");
  }
  const { public_key: applicationServerKey } = await ok(api.GET("/api/alerts/push-key"));
  const manager = (await registration())?.pushManager;
  if (manager === undefined) throw new Error("The app is still being installed. Try again.");
  // One made with another server's key cannot be used, nor replaced.
  await (await manager.getSubscription())?.unsubscribe();
  const made = await manager.subscribe({ userVisibleOnly: true, applicationServerKey });
  const { p256dh = "", auth = "" } = made.toJSON().keys ?? {};
  const body = {
    name: deviceName(navigator.userAgent, navigator.maxTouchPoints),
    kind: "web_push" as const,
    url: made.endpoint,
    keys: { p256dh, auth },
  };
  try {
    await ok(api.POST("/api/alerts/channels", { body }));
  } catch (e) {
    await made.unsubscribe();
    throw e;
  }
}

/** End this device's subscription, here and on the server. */
export async function turnOffPush(): Promise<void> {
  const mine = await subscription();
  if (mine === null) return;
  // First, so that it ends whatever the server answers.
  await mine.unsubscribe();
  const channels = await ok(api.GET("/api/alerts/channels"));
  for (const { id, url } of channels) {
    if (url !== mine.endpoint) continue;
    const path = { channel_id: id };
    await ok(api.DELETE("/api/alerts/channels/{channel_id}", { params: { path } }));
  }
}
