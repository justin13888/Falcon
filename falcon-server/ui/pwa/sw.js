// The service worker (adr/0079): it lets the installed app open without the
// server, and nothing more. It holds the app's own files, named by the build,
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
