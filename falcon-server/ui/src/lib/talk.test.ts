// The WAV writer, and that every way a talk can end switches the microphone
// off and sends nothing it was not told to. The browser's recorder is a
// stand-in; e2e/talk.spec.ts has the real one.
import { get } from "svelte/store";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { MAX_SECONDS, MIN_MS, RATE, Talk, wav } from "./talk";

class FakeTrack {
  live = true;
  onended: (() => void) | null = null;
  stop(): void {
    this.live = false;
  }
}

class FakeRecorder {
  static broken = false;
  state = "inactive";
  mimeType = "audio/webm";
  ondataavailable: ((event: { data: Blob }) => void) | null = null;
  onstop: (() => void) | null = null;
  onerror: (() => void) | null = null;
  start(): void {
    if (FakeRecorder.broken) throw new Error("no recorder");
    this.state = "recording";
  }
  stop(): void {
    this.state = "inactive";
    queueMicrotask(() => {
      this.ondataavailable?.({ data: new Blob(["speech"]) });
      this.onstop?.();
    });
  }
}

/** Every microphone opened. */
let tracks: FakeTrack[] = [];
let getUserMedia: () => Promise<unknown>;
let requests: Request[] = [];
let answer: (request: Request) => Promise<Response>;
let talk: Talk;

const open = () => {
  const track = new FakeTrack();
  tracks.push(track);
  return { getTracks: () => [track] };
};
const state = () => get(talk.state);
const settle = () => vi.advanceTimersByTimeAsync(0);
const problem = (status: number, detail: string) => async () =>
  Response.json({ status, detail }, { status });

/** Talk for `ms`, still held. */
async function speak(ms = 1_000) {
  await talk.press();
  expect(state().phase).toBe("recording");
  expect(tracks.at(-1)?.live).toBe(true);
  await vi.advanceTimersByTimeAsync(ms);
}

const expectNothingSent = async () => {
  await vi.advanceTimersByTimeAsync(60_000);
  expect(tracks.filter((track) => track.live)).toEqual([]);
  expect(requests).toEqual([]);
  expect(state().phase).toBe("idle");
};

beforeEach(() => {
  vi.useFakeTimers();
  tracks = [];
  requests = [];
  FakeRecorder.broken = false;
  getUserMedia = async () => open();
  answer = async () => new Response(null, { status: 204 });
  vi.stubGlobal("window", { isSecureContext: true });
  vi.stubGlobal("navigator", { mediaDevices: { getUserMedia: () => getUserMedia() } });
  vi.stubGlobal("MediaRecorder", FakeRecorder);
  vi.stubGlobal(
    "OfflineAudioContext",
    class {
      decodeAudioData = async () => ({
        length: 2,
        numberOfChannels: 2,
        getChannelData: (channel: number) => Float32Array.of(0.5, channel),
      });
    },
  );
  vi.stubGlobal("fetch", (request: Request) => {
    requests.push(request);
    return answer(request);
  });
  talk = new Talk("cam");
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("wav", () => {
  const samples = (file: ArrayBuffer) => [...new Int16Array(file, 44)];

  it("writes the header the server reads", () => {
    const file = wav(Float32Array.of(0, 1));
    const view = new DataView(file);
    const text = (at: number, end: number) => new TextDecoder().decode(file.slice(at, end));
    expect(text(0, 4)).toBe("RIFF");
    expect(view.getUint32(4, true)).toBe(file.byteLength - 8);
    expect(text(8, 16)).toBe("WAVEfmt ");
    expect(view.getUint32(16, true)).toBe(16);
    expect([20, 22, 32, 34].map((at) => view.getUint16(at, true))).toEqual([1, 1, 2, 16]);
    expect([24, 28].map((at) => view.getUint32(at, true))).toEqual([RATE, 2 * RATE]);
    expect(text(36, 40)).toBe("data");
    expect(view.getUint32(40, true)).toBe(4);
  });

  it("keeps every sample within 16 bits", () => {
    expect(samples(wav(Float32Array.of(0, 0.5, 1, -1, 1.3, -1.3)))).toEqual([
      0, 16_384, 32_767, -32_767, 32_767, -32_767,
    ]);
  });

  it("is never longer than the server takes", () => {
    const most = MAX_SECONDS * RATE;
    expect(samples(wav(new Float32Array(most)))).toHaveLength(most);
    expect(samples(wav(new Float32Array(most + 1)))).toHaveLength(most);
    expect(samples(wav(new Float32Array(most - 1)))).toHaveLength(most - 1);
  });
});

describe("Talk", () => {
  it("sends what was said, mixed to one channel, once let go", async () => {
    await speak();
    expect(requests).toEqual([]);
    const sent = talk.release();
    expect(tracks[0]?.live).toBe(false);
    expect(state().phase).toBe("sending");
    await sent;
    expect(state()).toEqual({ phase: "idle", note: "Sent.", failed: false });
    expect(requests).toHaveLength(1);
    const request = requests[0] as Request;
    expect(`${request.method} ${new URL(request.url).pathname}`).toBe("POST /api/cameras/cam/talk");
    expect(request.headers.get("content-type")).toBe("audio/wav");
    expect([...new Int16Array(await request.arrayBuffer(), 44)]).toEqual([16_384, 16_384]);
  });

  it("does not record when let go before the microphone was given", async () => {
    let give = (_: unknown) => {};
    getUserMedia = () => new Promise((resolve) => (give = resolve));
    const pressed = talk.press();
    await talk.release();
    expect(state().note).toContain("not ready yet");
    give(open());
    await pressed;
    await expectNothingSent();
  });

  it("records for a second press while the first still waits for its microphone", async () => {
    const gives: ((microphone: unknown) => void)[] = [];
    getUserMedia = () => new Promise((resolve) => gives.push(resolve));
    const first = talk.press();
    await talk.release();
    const second = talk.press();
    gives[1]?.(open());
    await second;
    gives[0]?.(open());
    await first;
    expect(tracks.map((track) => track.live)).toEqual([true, false]);
    expect(state().phase).toBe("recording");
  });

  it("sends nothing after a very short press, and says why", async () => {
    await speak(MIN_MS - 1);
    await talk.release();
    expect(state().note).toContain("Too short");
    await expectNothingSent();
  });

  it("switches off after the longest talk, which waits to be sent", async () => {
    await speak(MAX_SECONDS * 1000 - 1);
    expect(state().phase).toBe("recording");
    await vi.advanceTimersByTimeAsync(1);
    expect(state().phase).toBe("full");
    expect(tracks[0]?.live).toBe(false);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(requests).toEqual([]);
    await talk.release();
    expect(requests).toHaveLength(1);
  });

  it.each([
    ["discarded", 1_000, () => talk.discard()],
    ["stopped", 1_000, () => talk.stop()],
    ["discarded once full", 31_000, () => talk.discard()],
    ["unplugged", 1_000, () => tracks[0]?.onended?.()],
  ])("sends nothing when %s", async (_, ms, end) => {
    await speak(ms);
    end();
    expect(tracks[0]?.live).toBe(false);
    expect(state().phase).toBe("idle");
    // The button is let go after all.
    await talk.release();
    await expectNothingSent();
  });

  it("switches the microphone off when the recorder does not start", async () => {
    FakeRecorder.broken = true;
    await talk.press();
    expect(state()).toEqual({ phase: "idle", note: "no recorder", failed: true });
    await expectNothingSent();
  });

  it.each([
    ["NotAllowedError", "refused the microphone. Allow it"],
    ["NotFoundError", "No microphone was found. Connect one"],
    ["NotReadableError", "Close other apps"],
  ])("says what to do about %s", async (name, words) => {
    getUserMedia = () => Promise.reject(new DOMException("", name));
    await talk.press();
    expect(state().failed).toBe(true);
    expect(state().note).toContain(words);
    await expectNothingSent();
  });

  it("asks for HTTPS where the page is not secure", async () => {
    vi.stubGlobal("window", { isSecureContext: false });
    await talk.press();
    expect(state().note).toContain("https://");
    expect(tracks).toEqual([]);
  });

  it.each([
    [409, "somebody else is talking to this camera; try again when they are done", ""],
    [422, "this camera cannot be talked to: it has none", "An administrator can check"],
    [503, "the camera did not take the call", "Check that the camera is online"],
  ])("says why the server answered %i, and what to do", async (status, detail, advice) => {
    answer = problem(status, detail);
    await speak();
    await talk.release();
    expect(state()).toMatchObject({ phase: "idle", failed: true });
    expect(state().note?.toLowerCase()).toContain(detail);
    expect(state().note).toContain(advice);
  });

  it.each([422, 503])("does not blame the camera for a %i without a reason", async (status) => {
    // A proxy's error page.
    answer = async () => new Response("<h1>Sorry</h1>", { status });
    await speak();
    await talk.release();
    expect(state()).toEqual({
      phase: "idle",
      note: `Request failed (HTTP ${status}).`,
      failed: true,
    });
  });

  it("closes the request when stopped, and is ready again", async () => {
    answer = ({ signal }) =>
      new Promise((_, reject) => {
        signal.addEventListener("abort", () => reject(signal.reason));
      });
    await speak();
    const sent = talk.release();
    await settle();
    expect(requests).toHaveLength(1);
    talk.discard();
    expect(state().phase).toBe("sending");
    talk.stop();
    expect(requests[0]?.signal.aborted).toBe(true);
    await sent;
    expect(state()).toEqual({ phase: "idle", note: "Stopped.", failed: false });
    await speak();
  });

  it("sends nothing when stopped before the recording was converted", async () => {
    await speak();
    const sent = talk.release();
    talk.stop();
    await sent;
    await expectNothingSent();
  });
});
