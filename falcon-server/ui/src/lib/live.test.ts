// The players and the stream tokens they carry. The players run on fake timers
// against a stand-in for hls.js that records what it was given, and a stubbed
// API that numbers its tokens.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  MAX_RESTARTS,
  playLive,
  playRecorded,
  type RecordedPlayer,
  renewalDelay,
  withToken,
} from "./live";

const ORIGIN = "https://nvr.example";
const TOKEN_LIFE_MS = 600_000;

/**
 * The parts of a <video> the players use. Its media goes with its player, and as in a browser, one
 * without media reads 0 or where it was asked to start, which its next media is sought to.
 */
class FakeVideo extends EventTarget {
  paused = true;
  src = "";
  readyState = 0;
  private startAt = 0;
  private at = 0;

  get currentTime(): number {
    return this.startAt || this.at;
  }
  set currentTime(seconds: number) {
    if (this.readyState === 0) this.startAt = seconds;
    else this.at = seconds;
  }
  /** Its media's metadata arrives. */
  loaded(): void {
    this.readyState = 1;
    this.at = this.startAt;
    this.startAt = 0;
  }
  play(): Promise<void> {
    this.paused = false;
    return Promise.resolve();
  }
  load(): void {
    this.at = 0;
    this.readyState = 0;
    this.paused = true;
  }
  removeAttribute(): void {
    this.src = "";
  }
}

class FakeHls implements HlsPlayer {
  static readonly Events = { ERROR: "hlsError" };
  static supported = true;
  static isSupported = () => FakeHls.supported;
  static players: FakeHls[] = [];

  source = "";
  destroyed = false;
  private media: FakeVideo | null = null;
  private onError: ((event: string, data: { fatal: boolean }) => void) | null = null;

  constructor(readonly config: HlsConfig = {}) {
    FakeHls.players.push(this);
  }
  loadSource(url: string): void {
    this.source = url;
  }
  attachMedia(media: HTMLMediaElement): void {
    this.media = media as unknown as FakeVideo;
    this.media.load();
  }
  /** Footage arrives: hls.js moves on to its start position from anywhere before it. */
  loaded(): void {
    const media = this.media as FakeVideo;
    media.loaded();
    media.currentTime = Math.max(media.currentTime, this.config.startPosition ?? 0);
  }
  destroy(): void {
    this.destroyed = true;
    this.media?.load();
  }
  on(_event: string, listener: (event: string, data: { fatal: boolean }) => void): void {
    this.onError = listener;
  }
  fail(fatal = true): void {
    this.onError?.(FakeHls.Events.ERROR, { fatal });
  }
  /** The URL the player's next request for `url` goes to. */
  request(url: string): string {
    let sent = "";
    const xhr = { open: (_method: string, to: string) => (sent = to) };
    this.config.xhrSetup?.(xhr as unknown as XMLHttpRequest, url);
    return sent;
  }
}

/** The players running now. */
const running = () => FakeHls.players.filter((player) => !player.destroyed);
const newest = () => FakeHls.players[FakeHls.players.length - 1] as FakeHls;

/** What the API was asked, and whether it answers. */
let calls: string[] = [];
let up = true;
let stop: () => void = () => {};
let video: FakeVideo;
const element = () => video as unknown as HTMLVideoElement;
const settle = () => vi.advanceTimersByTimeAsync(0);

beforeEach(() => {
  vi.useFakeTimers({ now: Date.parse("2026-12-01T00:00:00Z") });
  calls = [];
  up = true;
  let issued = 0;
  video = new FakeVideo();
  FakeHls.players = [];
  FakeHls.supported = true;
  vi.stubGlobal("window", { Hls: FakeHls });
  vi.stubGlobal("location", { origin: ORIGIN });
  vi.stubGlobal("fetch", (path: string, init?: RequestInit) => {
    calls.push(`${init?.method ?? "GET"} ${path}`);
    if (!up) return Promise.resolve(new Response(null, { status: 503 }));
    issued++;
    const token = `t${issued}`;
    const expires_at = new Date(Date.now() + TOKEN_LIFE_MS).toISOString();
    const body = path.endsWith("/stream-token")
      ? { token, expires_at }
      : {
          master_url: `${ORIGIN}/streams/cam/live/sub/master.m3u8?token=${token}`,
          token,
          token_expires_at: expires_at,
        };
    return Promise.resolve(Response.json(body));
  });
});

afterEach(() => {
  stop();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("withToken", () => {
  it("replaces the token a playlist wrote and keeps the other parameters", () => {
    expect(withToken("/streams/c/segments/1.m4s?rec=r&token=old", "1.new-_")).toBe(
      "/streams/c/segments/1.m4s?rec=r&token=1.new-_",
    );
    expect(withToken("https://nvr.example/a.m3u8?_HLS_msn=7&token=old", "2.t")).toBe(
      "https://nvr.example/a.m3u8?_HLS_msn=7&token=2.t",
    );
  });

  it("adds one where there is none", () => {
    expect(withToken("/a.m3u8", "1.t")).toBe("/a.m3u8?token=1.t");
  });
});

describe("renewalDelay", () => {
  it("is half the time left, and does not spin when the clock runs ahead", () => {
    const now = Date.parse("2026-12-01T00:00:00Z");
    expect(renewalDelay("2026-12-01T00:10:00Z", now)).toBe(300_000);
    expect(renewalDelay("2026-11-30T00:00:00Z", now)).toBe(30_000);
  });
});

describe("playLive", () => {
  const LIVE = "GET /api/cameras/cam/live?stream=main";
  const RENEW = "POST /api/cameras/cam/stream-token";
  const start = async () => {
    stop = playLive(element(), "cam", "main");
    await settle();
  };

  it("puts the current token on each request, renewed at half its life", async () => {
    await start();
    expect(calls).toEqual([LIVE]);
    const player = newest();
    expect(player.source).toBe("/streams/cam/live/sub/master.m3u8?token=t1");
    expect(player.request("/streams/cam/live/sub/parts/1.0.m4s?token=t1")).toContain("token=t1");

    await vi.advanceTimersByTimeAsync(TOKEN_LIFE_MS / 2 - 1);
    expect(calls).toEqual([LIVE]);
    await vi.advanceTimersByTimeAsync(1);
    expect(calls).toEqual([LIVE, RENEW]);
    // The playlist hls.js holds still names the first token.
    expect(player.request("/streams/cam/live/sub/parts/9.0.m4s?token=t1")).toBe(
      "/streams/cam/live/sub/parts/9.0.m4s?token=t2",
    );

    // Three token lives on, the same player goes on with a token in date.
    await vi.advanceTimersByTimeAsync(3 * TOKEN_LIFE_MS);
    expect(calls).toEqual([LIVE, ...Array<string>(7).fill(RENEW)]);
    expect(player.request("a.m4s?token=t1")).toBe("a.m4s?token=t8");
    expect(running()).toEqual([player]);
  });

  it("asks again soon when a renewal fails", async () => {
    await start();
    up = false;
    await vi.advanceTimersByTimeAsync(TOKEN_LIFE_MS / 2);
    expect(newest().request("a.m4s")).toBe("a.m4s?token=t1");
    up = true;
    await vi.advanceTimersByTimeAsync(2_000);
    expect(newest().request("a.m4s")).toBe("a.m4s?token=t2");
  });

  it("starts again with a new token after a fatal error, for as long as it takes", async () => {
    await start();
    newest().fail(false);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(FakeHls.players).toHaveLength(1);

    for (let round = 2; round < 20; round++) {
      newest().fail();
      expect(running()).toEqual([]);
      await vi.advanceTimersByTimeAsync(2_000);
      expect(running()).toEqual([newest()]);
      expect(newest().request("a.m4s")).toBe(`a.m4s?token=t${round}`);
      expect(newest().config.startPosition).toBeUndefined();
    }
  });

  it("starts once the API answers again", async () => {
    up = false;
    await start();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(FakeHls.players).toEqual([]);
    up = true;
    await vi.advanceTimersByTimeAsync(2_000);
    expect(running()).toHaveLength(1);
  });

  it("leaves nothing running once stopped", async () => {
    await start();
    newest().fail();
    stop();
    await vi.advanceTimersByTimeAsync(3 * TOKEN_LIFE_MS);
    expect(running()).toEqual([]);
    expect(calls).toEqual([LIVE]);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("asks for a new token when the browser's own player stops", async () => {
    FakeHls.supported = false;
    await start();
    expect(video.src).toBe("/streams/cam/live/sub/master.m3u8?token=t1");
    video.dispatchEvent(new Event("error"));
    await vi.advanceTimersByTimeAsync(2_000);
    expect(video.src).toBe("/streams/cam/live/sub/master.m3u8?token=t2");
  });
});

describe("playRecorded", () => {
  const RENEW = "POST /api/cameras/cam/stream-token";
  const VOD = "https://nvr.example/streams/cam/vod.m3u8?start=a&end=b&token=old";
  let gaveUp = 0;
  let player: RecordedPlayer;
  const start = async () => {
    gaveUp = 0;
    player = playRecorded(element(), "cam", VOD, () => gaveUp++);
    stop = player.stop;
    await settle();
  };

  it("opens with a token issued now, from the start of the window", async () => {
    video.currentTime = 77; // Left by the footage shown before.
    await start();
    expect(calls).toEqual([RENEW]);
    expect(newest().source).toBe("/streams/cam/vod.m3u8?start=a&end=b&token=t1");
    expect(newest().config.startPosition).toBeUndefined();
    expect(video.paused).toBe(true);
  });

  it("goes on where it stopped, with a new token", async () => {
    await start();
    void video.play();
    video.currentTime = 1234.5;
    newest().fail();
    await vi.advanceTimersByTimeAsync(2_000);
    expect(running()).toEqual([newest()]);
    expect(newest().request("a.m4s")).toBe("a.m4s?token=t2");
    expect(newest().config.startPosition).toBe(1234.5);
    expect(video.paused).toBe(false);
  });

  it("stays paused where the viewer paused it", async () => {
    await start();
    video.currentTime = 60;
    newest().fail();
    await vi.advanceTimersByTimeAsync(2_000);
    newest().loaded();
    expect(video.currentTime).toBe(60);
    expect(video.paused).toBe(true);
  });

  it("starts where the viewer sought before it had media", async () => {
    await start();
    newest().fail();
    video.currentTime = 90;
    void video.play();
    await vi.advanceTimersByTimeAsync(2_000);
    expect(newest().config.startPosition).toBe(90);
    expect(video.paused).toBe(false);
  });

  it("gives up on footage that never loads, waiting longer each time", async () => {
    await start();
    for (let restart = 0; restart < MAX_RESTARTS; restart++) {
      newest().fail();
      const delay = 2_000 * 2 ** restart;
      await vi.advanceTimersByTimeAsync(delay - 1);
      expect(running()).toEqual([]);
      await vi.advanceTimersByTimeAsync(1);
      expect(running()).toHaveLength(1);
    }
    expect(gaveUp).toBe(0);
    newest().fail();
    expect(gaveUp).toBe(1);
    await vi.advanceTimersByTimeAsync(3 * TOKEN_LIFE_MS);
    expect(FakeHls.players).toHaveLength(MAX_RESTARTS + 1);
    expect(running()).toEqual([]);
  });

  it("gives up as well when no token can be had", async () => {
    up = false;
    await start();
    await vi.advanceTimersByTimeAsync(3 * TOKEN_LIFE_MS);
    expect(gaveUp).toBe(1);
    expect(calls).toHaveLength(MAX_RESTARTS + 1);
  });

  it("does not add up failures that playback got past", async () => {
    await start();
    for (let hour = 1; hour <= 3 * MAX_RESTARTS; hour++) {
      video.currentTime = hour * 3600;
      newest().fail();
      await vi.advanceTimersByTimeAsync(2_000);
      expect(newest().config.startPosition).toBe(hour * 3600);
    }
    expect(gaveUp).toBe(0);
  });

  it("goes on where it stopped in the browser's own player too", async () => {
    FakeHls.supported = false;
    await start();
    video.currentTime = 300;
    video.dispatchEvent(new Event("error"));
    await vi.advanceTimersByTimeAsync(2_000);
    expect(video.src).toBe("/streams/cam/vod.m3u8?start=a&end=b&token=t2");
    expect(video.currentTime).toBe(300);
  });

  // A currentTime of 0 is the start of the window when the viewer went there,
  // and says nothing when the element has no media.
  describe.each([
    { name: "hls.js", hlsJs: true },
    { name: "the browser's own player", hlsJs: false },
  ])("restarting in $name", ({ hlsJs }) => {
    const loaded = () => (hlsJs ? newest().loaded() : video.loaded());
    const fail = () => {
      if (hlsJs) newest().fail();
      else video.dispatchEvent(new Event("error"));
    };
    const failAt = async (seconds: number) => {
      FakeHls.supported = hlsJs;
      await start();
      loaded();
      video.currentTime = seconds;
      fail();
      expect(video.readyState).toBe(0);
      expect(video.currentTime).toBe(0);
    };

    it("starts from 0 where the viewer sought it during the wait", async () => {
      await failAt(1234);
      player.seek(0);
      await vi.advanceTimersByTimeAsync(2_000);
      loaded();
      expect(video.currentTime).toBe(0);
    });

    it("keeps the last of several seeks made during the wait", async () => {
      await failAt(1234);
      player.seek(90);
      player.seek(0);
      await vi.advanceTimersByTimeAsync(2_000);
      loaded();
      expect(video.currentTime).toBe(0);
    });

    it("starts from 0 where the viewer rewound to it before the failure", async () => {
      await failAt(1234);
      await vi.advanceTimersByTimeAsync(2_000);
      loaded();
      expect(video.currentTime).toBe(1234);
      video.currentTime = 0;
      fail();
      await vi.advanceTimersByTimeAsync(4_000);
      loaded();
      expect(video.currentTime).toBe(0);
    });

    it("starts from 0 where the viewer sought it before the new player had media", async () => {
      await failAt(1234);
      void video.play();
      await vi.advanceTimersByTimeAsync(2_000);
      player.seek(0);
      await settle();
      loaded();
      expect(video.currentTime).toBe(0);
      expect(video.paused).toBe(false);
      if (hlsJs) expect(running()).toEqual([newest()]);
    });

    it("seeks back within loaded footage without opening it again", async () => {
      await failAt(1234);
      await vi.advanceTimersByTimeAsync(2_000);
      loaded();
      const players = [...FakeHls.players];
      const asked = [...calls];
      player.seek(60);
      await settle();
      expect(FakeHls.players).toEqual(players);
      expect(calls).toEqual(asked);
      expect(video.currentTime).toBe(60);
    });

    it("seeks on before the new player has media without opening it again", async () => {
      await failAt(1234);
      await vi.advanceTimersByTimeAsync(2_000);
      const players = [...FakeHls.players];
      const asked = [...calls];
      player.seek(2000);
      await settle();
      expect(FakeHls.players).toEqual(players);
      expect(calls).toEqual(asked);
      loaded();
      expect(video.currentTime).toBe(2000);
    });

    it("stays paused where the viewer paused the new player, then sought back", async () => {
      await failAt(1234);
      void video.play();
      await vi.advanceTimersByTimeAsync(2_000);
      expect(video.paused).toBe(false);
      video.paused = true;
      player.seek(60);
      await settle();
      loaded();
      expect(video.currentTime).toBe(60);
      expect(video.paused).toBe(true);
    });

    it("plays where the viewer first pressed play on the new player, then sought back", async () => {
      await failAt(1234);
      await vi.advanceTimersByTimeAsync(2_000);
      expect(video.paused).toBe(true);
      void video.play();
      player.seek(60);
      await settle();
      loaded();
      expect(video.currentTime).toBe(60);
      expect(video.paused).toBe(false);
    });

    it("keeps its place when the element is reset during the wait", async () => {
      await failAt(1234);
      video.load();
      await vi.advanceTimersByTimeAsync(2_000);
      loaded();
      expect(video.currentTime).toBe(1234);
    });

    it("keeps its place through failures before any media loads", async () => {
      await failAt(1234);
      await vi.advanceTimersByTimeAsync(2_000);
      fail();
      up = false; // The next restart gets no token either.
      await vi.advanceTimersByTimeAsync(4_000);
      up = true;
      await vi.advanceTimersByTimeAsync(8_000);
      loaded();
      expect(video.currentTime).toBe(1234);
    });

    it("keeps its place when it fails between the metadata and the footage", async () => {
      await failAt(1234);
      await vi.advanceTimersByTimeAsync(2_000);
      video.loaded();
      fail();
      await vi.advanceTimersByTimeAsync(4_000);
      loaded();
      expect(video.currentTime).toBe(1234);
    });
  });
});
