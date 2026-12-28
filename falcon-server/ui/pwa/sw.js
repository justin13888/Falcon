// The service worker (adr/0079): it lets the installed app open without the
// server, and shows alerts while the app is closed. It holds the app's own files, named by the build,
// and the shell. It never answers for `/api` or `/streams`, so what the app
// shows of the cameras is always the server's own answer, and nothing
// recorded or personal is kept on the device.
//
// vite.config.ts puts the build's version and files in for the two names.
const CACHE = `falcon-ui-${__VERSION__}`;
const FILES = __FILES__;
const SHELL = "/ui";

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches
      .open(CACHE)
      // Past the HTTP cache: a file whose name stays may have changed.
      .then((cache) =>
        cache.addAll([SHELL, ...FILES].map((url) => new Request(url, { cache: "reload" }))),
      )
      // A page loads all of its files at once, so none is left waiting for
      // one that goes away with the older version.
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((names) =>
        Promise.all(
          names
            .filter((name) => name.startsWith("falcon-ui-") && name !== CACHE)
            .map((name) => caches.delete(name)),
        ),
      )
      .then(() => self.clients.claim()),
  );
});

/** The server's shell, which carries its settings; the last one seen while it is away. */
async function shell(request) {
  const cache = await caches.open(CACHE);
  try {
    const response = await fetch(request);
    if (response.ok) await cache.put(SHELL, response.clone());
    return response;
  } catch (error) {
    const kept = await cache.match(SHELL);
    if (kept === undefined) throw error;
    return kept;
  }
}

async function file(request) {
  const cache = await caches.open(CACHE);
  return (await cache.match(request)) ?? fetch(request);
}

self.addEventListener("fetch", (event) => {
  const { request } = event;
  const url = new URL(request.url);
  if (request.method !== "GET" || url.origin !== self.location.origin) return;
  // Only this app's own pages: the scope is a prefix, and matches more.
  if (request.mode === "navigate") {
    if (url.pathname === "/ui" || url.pathname.startsWith("/ui/"))
      event.respondWith(shell(request));
  } else if (FILES.includes(url.pathname)) {
    event.respondWith(file(request));
  }
});

// An alert while the app is closed (adr/0094), in the form of Declarative Web
// Push. A browser that knows the form may show it without asking the worker.
self.addEventListener("push", (event) => {
  let notification;
  try {
    ({ notification } = event.data.json());
  } catch {
    // Each push has to be shown, even one that cannot be read.
  }
  const { title = "Falcon", body, tag, silent, navigate } = notification ?? {};
  event.waitUntil(
    self.registration.showNotification(title, {
      body,
      tag,
      silent,
      icon: "/ui/icons/icon-192.png",
      data: { navigate },
    }),
  );
});

/** The app's own page that `navigate` names, or its first. */
function page(navigate) {
  try {
    const url = new URL(navigate);
    if (url.origin === self.location.origin && url.pathname.startsWith("/ui/")) return url.href;
  } catch {
    // Not a URL.
  }
  return new URL("/ui", self.location.origin).href;
}

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const url = page(event.notification.data?.navigate);
  event.waitUntil(
    self.clients.matchAll({ type: "window" }).then(async ([open]) => {
      try {
        await (await open.navigate(url)).focus();
      } catch {
        // No window is open, or it cannot be taken there.
        await self.clients.openWindow(url);
      }
    }),
  );
});
