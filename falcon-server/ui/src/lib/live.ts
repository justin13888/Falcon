// Playing a camera's HLS in a <video> (docs/stream/hls.md). A stream URL
// carries a token that admits it for minutes, and hls.js resolves every
// media URL against the playlist it loaded, so the token is put on each
// request as it is sent: renewing it never interrupts playback.
import type { components } from "../api/schema";
import { apiFetch } from "./auth";

type LiveStream = components["schemas"]["LiveStream"];
type StreamToken = components["schemas"]["StreamToken"];
type StreamKind = components["schemas"]["StreamKind"];

/** How long to wait before starting a player again after it failed. */
const RESTART_MS = 2_000;

/** `url` with its `token` parameter set to `token`, relative ones included. */
export function withToken(url: string, token: string): string {
  const [path = "", query = ""] = url.split("?", 2);
  const params = new URLSearchParams(query);
  params.set("token", token);
  return `${path}?${params.toString()}`;
}

/**
 * Milliseconds until a token that expires at `expiresAt` is renewed: half its remaining life, and
 * at least 30 s, so a browser whose clock runs ahead of the server does not renew without pause.
 */
export function renewalDelay(expiresAt: string, now: number): number {
  return Math.max(30_000, (Date.parse(expiresAt) - now) / 2);
}

async function json<T>(method: string, path: string): Promise<T> {
  const response = await apiFetch(method, path);
  if (!response.ok) throw new Error(`${path}: HTTP ${response.status}`);
  return (await response.json()) as T;
}

const liveStream = (cameraId: string, stream?: StreamKind) =>
  json<LiveStream>("GET", `/api/cameras/${cameraId}/live${stream ? `?stream=${stream}` : ""}`);

const streamToken = (cameraId: string) =>
  json<StreamToken>("POST", `/api/cameras/${cameraId}/stream-token`);

/** Where a player starts: a playlist, and the token its requests carry. */
interface Source extends StreamToken {
  url: string;
}

/** The path and query of `url`: the page's own origin serves the streams. */
function sameOrigin(url: string): string {
  const { pathname, search } = new URL(url, location.origin);
  return pathname + search;
}

/** Keep `video` playing what `open` names, until the returned function is called. */
function play(
  video: HTMLVideoElement,
  cameraId: string,
  open: () => Promise<Source>,
  config: HlsConfig,
): () => void {
  let stopped = false;
  let hls: HlsPlayer | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let restart: ReturnType<typeof setTimeout> | undefined;

  function close() {
    clearTimeout(timer);
    hls?.destroy();
    hls = null;
  }

  function failed() {
    if (stopped) return;
    close();
    clearTimeout(restart);
    restart = setTimeout(() => void start(), RESTART_MS);
  }

  async function start() {
    let source: Source;
    try {
      source = await open();
    } catch {
      failed();
      return;
    }
    if (stopped) return;
    let token = source.token;

    function renewAfter(delay: number) {
      timer = setTimeout(() => {
        streamToken(cameraId).then(
          (next) => {
            token = next.token;
            if (hls !== null) renewAfter(renewalDelay(next.expires_at, Date.now()));
          },
          () => {
            if (hls !== null) renewAfter(RESTART_MS);
          },
        );
      }, delay);
    }

    // Safari plays HLS itself, but gives no way to renew a token, so it is
    // left to that only where hls.js cannot run.
    if (window.Hls?.isSupported()) {
      const player = new window.Hls({
        ...config,
        xhrSetup: (xhr, url) => xhr.open("GET", withToken(url, token), true),
      });
      hls = player;
      player.on(window.Hls.Events.ERROR, (_event, data) => {
        if (data.fatal && hls === player) failed();
      });
      player.loadSource(source.url);
      player.attachMedia(video);
      renewAfter(renewalDelay(source.expires_at, Date.now()));
    } else {
      video.src = source.url;
    }
  }

  // Only the native player reports here; it stops when its token expires.
  const onError = () => {
    if (hls === null) failed();
  };
  video.addEventListener("error", onError);
  void start();
  return () => {
    stopped = true;
    video.removeEventListener("error", onError);
    clearTimeout(restart);
    close();
  };
}

/** Play a camera live: its substream when it has one, unless `stream` says otherwise. */
export function playLive(
  video: HTMLVideoElement,
  cameraId: string,
  stream?: StreamKind,
): () => void {
  return play(
    video,
    cameraId,
    async () => {
      const live = await liveStream(cameraId, stream);
      return {
        url: sameOrigin(live.master_url),
        token: live.token,
        expires_at: live.token_expires_at,
      };
    },
    { liveDurationInfinity: true, lowLatencyMode: true, maxLiveSyncPlaybackRate: 1.1 },
  );
}

/** Play recorded footage from a VOD playlist's URL. */
export function playRecorded(
  video: HTMLVideoElement,
  cameraId: string,
  vodUrl: string,
): () => void {
  return play(
    video,
    cameraId,
    async () => {
      const fresh = await streamToken(cameraId);
      return { ...fresh, url: withToken(sameOrigin(vodUrl), fresh.token) };
    },
    {},
  );
}
