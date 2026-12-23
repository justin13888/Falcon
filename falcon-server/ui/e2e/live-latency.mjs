// Glass-to-glass latency of a camera's live stream in a headless browser
// (docs/operations/testing.md "Live latency"). Driven by
// falcon-server/tests/live_latency.rs, which films a clock: every frame
// carries the wall-clock millisecond it was drawn at. This plays the stream
// with the ops UI's own player, reads the clock off the displayed pixels, and
// prints how far behind it was as JSON.
import { fileURLToPath } from "node:url";
import { chromium } from "playwright";
import { build } from "vite";

const { ORIGIN, USERNAME, PASSWORD, CAMERA, STREAM, SETTLE_MS, MEASURE_MS } = process.env;

// The player module alone, as a classic script that names it `Live`.
const [{ output }] = await build({
  root: fileURLToPath(new URL("..", import.meta.url)),
  configFile: false,
  logLevel: "error",
  build: {
    write: false,
    target: "es2022",
    lib: { entry: "src/lib/live.ts", formats: ["iife"], name: "Live" },
  },
});

const browser = await chromium.launch({
  args: ["--autoplay-policy=no-user-gesture-required"],
});
try {
  // The UI's content policy forbids the injected script and canvas read.
  const context = await browser.newContext({ bypassCSP: true });
  const page = await context.newPage();
  page.on("pageerror", (error) => console.error("page:", error));
  page.on("response", (response) => {
    if (response.status() >= 400) console.error(response.status(), response.url().split("?")[0]);
  });
  await page.goto(`${ORIGIN}/ui/`);
  await page.addScriptTag({ content: output[0].code });
  const result = await page.evaluate(measure, {
    username: USERNAME,
    password: PASSWORD,
    camera: CAMERA,
    stream: STREAM,
    settle: Number(SETTLE_MS),
    duration: Number(MEASURE_MS),
  });
  console.log(JSON.stringify(result));
} finally {
  await browser.close();
}

/** Runs in the page. */
async function measure({ username, password, camera, stream, settle, duration }) {
  const login = await fetch("/api/auth/login", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ username, password }),
  });
  if (!login.ok) throw new Error(`login: HTTP ${login.status}`);

  const video = document.createElement("video");
  video.muted = true;
  video.autoplay = true;
  document.body.replaceChildren(video);
  const canvas = document.createElement("canvas");
  const pixels = canvas.getContext("2d", { willReadFrequently: true });

  // The clock: 32 blocks across for the low bits of the millisecond, most
  // significant first, and the same inverted in the lower half as a check.
  function readClock() {
    const { videoWidth: width, videoHeight: height } = video;
    canvas.width = width;
    canvas.height = height;
    pixels.drawImage(video, 0, 0);
    const row = (y) => pixels.getImageData(0, Math.floor(height * y), width, 1).data;
    const [upper, lower] = [row(0.25), row(0.75)];
    let value = 0;
    for (let bit = 0; bit < 32; bit++) {
      const x = Math.floor(((bit + 0.5) * width) / 32) * 4;
      const [on, off] = [upper[x] > 128, lower[x] > 128];
      if (on === off) return null;
      value = value * 2 + (on ? 1 : 0);
    }
    return value;
  }

  const started = Date.now();
  let first = null;
  let unreadable = 0;
  const latencies = [];
  let stalls = 0;
  video.addEventListener("waiting", () => {
    if (first !== null && Date.now() - first > settle) stalls++;
  });
  const stop = Live.playLive(video, camera, stream);
  await new Promise((resolve, reject) => {
    const deadline = setTimeout(() => reject(new Error("nothing was played")), 30_000);
    const onFrame = () => {
      const now = Date.now();
      if (first === null) {
        first = now;
        clearTimeout(deadline);
        setTimeout(resolve, settle + duration);
      }
      if (now - first >= settle) {
        const drawn = readClock();
        if (drawn === null) unreadable++;
        // Both ends of the difference are taken modulo 2^32.
        else latencies.push((now % 2 ** 32) - drawn);
      }
      video.requestVideoFrameCallback(onFrame);
    };
    video.requestVideoFrameCallback(onFrame);
  });
  stop();
  latencies.sort((a, b) => a - b);
  const quantile = (q) =>
    latencies[Math.min(latencies.length - 1, Math.floor(latencies.length * q))];
  return {
    first_frame_ms: first - started,
    frames: latencies.length,
    unreadable,
    stalls,
    p50_ms: quantile(0.5),
    p95_ms: quantile(0.95),
    max_ms: latencies.at(-1),
  };
}
