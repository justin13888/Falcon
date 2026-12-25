// Playing a camera's HLS in a <video>. A stream URL carries a token that
// admits it for minutes, and hls.js resolves every media URL against the
// playlist it loaded, so the token is put on each request as it is sent:
// renewing it never interrupts playback.
import type { components } from "../api/schema";
import { apiFetch } from "./auth";

type LiveStream = components["schemas"]["LiveStream"];
type StreamToken = components["schemas"]["StreamToken"];
type StreamKind = components["schemas"]["StreamKind"];

/** How long to wait before starting a player again after it failed. */
const RESTART_MS = 2_000;

/** Restarts of recorded footage that got nowhere before its player gives up. */
export const MAX_RESTARTS = 5;

/** Seconds between two failures of recorded footage that make the second one a new failure. */
const NEW_FAILURE_S = 10;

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

/** The player of a window of recorded footage. */
export interface RecordedPlayer {
  /** Go to `offset` seconds into the footage. */
  seek(offset: number): void;
  stop(): void;
}

/** The path and query of `url`: the page's own origin serves the streams. */
function sameOrigin(url: string): string {
  const { pathname, search } = new URL(url, location.origin);
  return pathname + search;
}

/**
 * Keep `video` playing what `open` names, until the returned player is stopped.
 *
 * A live player that failed starts again for as long as it takes. With `onGiveUp` the footage is
 * recorded: its player starts again where it stopped, waits longer each time, and calls `onGiveUp`
 * instead once `MAX_RESTARTS` in a row failed at about the same place, as footage that is gone
 * never loads.
 */
function play(
  video: HTMLVideoElement,
  cameraId: string,
  open: () => Promise<Source>,
  config: HlsConfig,
  onGiveUp?: () => void,
): RecordedPlayer {
  let stopped = false;
  let hls: HlsPlayer | null = null;
  /** The browser is playing by itself, without hls.js. */
  let native = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let restart: ReturnType<typeof setTimeout> | undefined;

  // Recorded footage only: where to start again, whether to go on playing,
  // and the restarts since playback last got anywhere.
  let position = 0;
  let playing = false;
  let failedAt = 0;
  let restarts = 0;

  /**
   * Note where `video` is. One without media reads where it was asked to start, or 0, which says
   * nothing: `seek` notes a viewer going to 0 then.
   */
  function notePosition() {
    if (video.readyState > 0 || video.currentTime > 0) position = video.currentTime;
  }

  function close() {
    clearTimeout(timer);
    hls?.destroy();
    hls = null;
    if (native) {
      native = false;
      video.removeAttribute("src");
      video.load();
    }
  }

  function failed() {
    if (stopped) return;
    if (onGiveUp !== undefined) {
      notePosition();
      if (hls !== null || native) playing = !video.paused;
      if (Math.abs(position - failedAt) >= NEW_FAILURE_S) restarts = 0;
      failedAt = position;
    }
    close();
    if (onGiveUp !== undefined && restarts >= MAX_RESTARTS) {
      onGiveUp();
      return;
    }
    const delay = onGiveUp === undefined ? RESTART_MS : RESTART_MS * 2 ** restarts;
    restarts++;
    clearTimeout(restart);
    restart = setTimeout(() => void start(), delay);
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
    if (onGiveUp !== undefined) {
      // The viewer may have sought or pressed play since.
      notePosition();
      playing ||= !video.paused;
    }

    function renewAfter(player: HlsPlayer, delay: number) {
      timer = setTimeout(() => {
        streamToken(cameraId).then(
          (next) => {
            token = next.token;
            if (hls === player) {
              renewAfter(player, renewalDelay(next.expires_at, Date.now()));
            }
          },
          () => {
            if (hls === player) renewAfter(player, RESTART_MS);
          },
        );
      }, delay);
    }

    // Safari plays HLS itself, but gives no way to renew a token, so it is
    // left to that only where hls.js cannot run.
    if (window.Hls?.isSupported()) {
      const player = new window.Hls({
        ...config,
        ...(position > 0 ? { startPosition: position } : {}),
        xhrSetup: (xhr, url) => xhr.open("GET", withToken(url, token), true),
      });
      hls = player;
      player.on(window.Hls.Events.ERROR, (_event, data) => {
        if (data.fatal && hls === player) failed();
      });
      player.loadSource(source.url);
      player.attachMedia(video);
      renewAfter(player, renewalDelay(source.expires_at, Date.now()));
    } else {
      native = true;
      video.src = source.url;
    }
    // Taken up as the metadata loads, so `video` reads its place from then on.
    if (position > 0) video.currentTime = position;
    // New media leaves the element paused.
    if (playing) {
      video.play().catch(() => {
        /* autoplay policies may refuse; the operator presses play */
      });
    }
  }

  // Only the native player reports here; it stops when its token expires.
  const onError = () => {
    if (native) failed();
  };
  video.addEventListener("error", onError);
  void start();
  return {
    seek(offset) {
      const before = position;
      position = offset;
      video.currentTime = offset;
      // hls.js moves on to the position it was opened with from anywhere before it.
      if (hls !== null && video.readyState === 0 && offset < before) {
        playing = !video.paused;
        close();
        void start();
      }
    },
    stop() {
      stopped = true;
      video.removeEventListener("error", onError);
      clearTimeout(restart);
      close();
    },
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
  ).stop;
}

/** Play recorded footage from a VOD playlist's URL. `onGiveUp` hears of footage that cannot be. */
export function playRecorded(
  video: HTMLVideoElement,
  cameraId: string,
  vodUrl: string,
  onGiveUp: () => void,
): RecordedPlayer {
  // A seek of the footage shown before is not one of this footage.
  video.currentTime = 0;
  return play(
    video,
    cameraId,
    async () => {
      const fresh = await streamToken(cameraId);
      return { ...fresh, url: withToken(sameOrigin(vodUrl), fresh.token) };
    },
    {},
    onGiveUp,
  );
}
