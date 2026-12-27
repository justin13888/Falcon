// Push-to-talk (adr/0082): the microphone is recorded, and what was said is
// sent in one request. The microphone is on in the phase `recording` and in no
// other, and nothing is sent but by `release`.
import { type Readable, writable } from "svelte/store";

import { ApiError, api, describeError, ok } from "./api";
import { failureMessage } from "./auth";

/** What the server takes: 16-bit mono PCM at this rate, for at most this long. */
export const RATE = 8_000;
export const MAX_SECONDS = 30;
/** A press shorter than this is a slip. */
export const MIN_MS = 500;

/**
 * `asking` for the microphone, `recording` from it, `full` once the longest recording is made and
 * waits to be sent, and `sending` until the camera has been sent it.
 */
export type Phase = "idle" | "asking" | "recording" | "full" | "sending";

export interface TalkState {
  phase: Phase;
  /** How the last talk ended. */
  note: string | null;
  /** Whether it ended in an error. */
  failed: boolean;
}

/** `samples` in `[-1, 1]` at `RATE` as a WAV file, cut to the longest the server takes. */
export function wav(samples: Float32Array): ArrayBuffer {
  const count = Math.min(samples.length, MAX_SECONDS * RATE);
  const file = new ArrayBuffer(44 + count * 2);
  const view = new DataView(file);
  const text = (at: number, value: string) => {
    for (let i = 0; i < value.length; i++) view.setUint8(at + i, value.charCodeAt(i));
  };
  text(0, "RIFF");
  view.setUint32(4, 36 + count * 2, true);
  text(8, "WAVEfmt ");
  view.setUint32(16, 16, true);
  view.setUint16(20, 1, true); // PCM
  view.setUint16(22, 1, true); // channels
  view.setUint32(24, RATE, true);
  view.setUint32(28, RATE * 2, true); // bytes a second
  view.setUint16(32, 2, true); // bytes a frame
  view.setUint16(34, 16, true); // bits a sample
  text(36, "data");
  view.setUint32(40, count * 2, true);
  for (let i = 0; i < count; i++) {
    // Resampling may overshoot what it was given.
    const sample = Math.max(-1, Math.min(1, samples[i] ?? 0));
    view.setInt16(44 + i * 2, Math.round(sample * 0x7fff), true);
  }
  return file;
}

/** Audio in any format the browser reads, as the file the server takes. */
export async function toSpeech(audio: Blob): Promise<ArrayBuffer> {
  // Decoding resamples to the context's rate, and filters out what that rate
  // cannot carry. Playing a buffer into the context would not filter.
  const context = new OfflineAudioContext(1, 1, RATE);
  const decoded = await context.decodeAudioData(await audio.arrayBuffer()).catch(() => {
    throw new Error("The recording could not be read, and nothing was sent. Try again.");
  });
  const mono = new Float32Array(decoded.length);
  for (let channel = 0; channel < decoded.numberOfChannels; channel++) {
    const samples = decoded.getChannelData(channel);
    for (let i = 0; i < mono.length; i++) {
      mono[i] = (mono[i] ?? 0) + (samples[i] ?? 0) / decoded.numberOfChannels;
    }
  }
  return wav(mono);
}

const MICROPHONE: Record<string, string> = {
  NotAllowedError:
    "The browser refused the microphone. Allow it for this site in the browser's settings, then try again.",
  NotFoundError: "No microphone was found. Connect one, then try again.",
  NotReadableError:
    "The microphone could not be opened. Close other apps that use it, then try again.",
};

async function openMicrophone(): Promise<MediaStream> {
  if (!window.isSecureContext) {
    throw new Error(
      "Browsers give a microphone only to a page opened over HTTPS. Open Falcon at an https:// address to talk.",
    );
  }
  if (navigator.mediaDevices === undefined || typeof MediaRecorder === "undefined") {
    throw new Error("This browser cannot record sound. Use another one to talk.");
  }
  try {
    return await navigator.mediaDevices.getUserMedia({ audio: { channelCount: 1 } });
  } catch (e) {
    const known = e instanceof DOMException ? MICROPHONE[e.name] : undefined;
    throw known === undefined ? e : new Error(known);
  }
}

function switchOff(microphone: MediaStream): void {
  for (const track of microphone.getTracks()) track.stop();
}

/** What to do about a refusal, where the server's sentence does not say. */
const ADVICE: Record<number, string> = {
  422: "An administrator can check its settings.",
  503: "Check that the camera is online, then try again.",
};

function describeRefusal(e: unknown): string {
  const why = describeError(e);
  if (!(e instanceof ApiError)) return why;
  const advice = ADVICE[e.status];
  // Without a reason it may be a proxy's answer, and nothing the camera did.
  const unexplained = why === failureMessage(e.status, null, null);
  if (advice === undefined || unexplained) return why;
  return `${why.charAt(0).toUpperCase()}${why.slice(1)}. ${advice}`;
}

/** A recording being made, or made and not sent. */
interface Take {
  startedAt: number;
  audio: Promise<Blob>;
  /** End it, and switch the microphone off. */
  stop(): void;
}

/** Talking to one camera. */
export class Talk {
  readonly #cameraId: string;
  readonly #state = writable<TalkState>({ phase: "idle", note: null, failed: false });
  readonly state: Readable<TalkState> = { subscribe: this.#state.subscribe };
  #phase: Phase = "idle";
  /** The talk under way, aborted when it is given up. */
  #turn = new AbortController();
  #take: Take | null = null;

  constructor(cameraId: string) {
    this.#cameraId = cameraId;
  }

  #enter(phase: Phase, note: string | null = null, failed = false): void {
    this.#phase = phase;
    this.#state.set({ phase, note, failed });
  }

  /** Start to record, unless a talk is under way. */
  async press(): Promise<void> {
    if (this.#phase !== "idle") return;
    const turn = new AbortController();
    this.#turn = turn;
    this.#enter("asking");
    let microphone: MediaStream | null = null;
    try {
      microphone = await openMicrophone();
      if (turn.signal.aborted) {
        switchOff(microphone);
        return;
      }
      this.#take = this.#record(microphone);
      this.#enter("recording");
    } catch (e) {
      if (microphone !== null) switchOff(microphone);
      if (!turn.signal.aborted) this.#enter("idle", describeError(e), true);
    }
  }

  #record(microphone: MediaStream): Take {
    const recorder = new MediaRecorder(microphone);
    const chunks: Blob[] = [];
    const audio = new Promise<Blob>((resolve) => {
      recorder.ondataavailable = ({ data }) => chunks.push(data);
      recorder.onstop = () => resolve(new Blob(chunks, { type: recorder.mimeType }));
    });
    const lost = () => {
      if (this.#phase === "recording") {
        this.#giveUp(
          "The microphone stopped, and nothing was sent. Check it, then try again.",
          true,
        );
      }
    };
    recorder.onerror = lost;
    // Unplugged, or its permission withdrawn: `stop` below does not fire this.
    for (const track of microphone.getTracks()) track.onended = lost;
    recorder.start();
    const stop = () => {
      clearTimeout(limit);
      if (recorder.state !== "inactive") recorder.stop();
      switchOff(microphone);
    };
    const limit = setTimeout(() => {
      stop();
      this.#enter("full");
    }, MAX_SECONDS * 1000);
    return { startedAt: performance.now(), audio, stop };
  }

  #giveUp(note: string | null, failed = false): void {
    this.#turn.abort();
    this.#take?.stop();
    this.#take = null;
    this.#enter("idle", note, failed);
  }

  /** Send what was said. */
  async release(): Promise<void> {
    if (this.#phase === "asking") {
      this.#giveUp(
        "Nothing was sent: the microphone was not ready yet. If the browser asks for it, allow it, then try again.",
      );
      return;
    }
    const take = this.#take;
    if (take === null) return;
    if (performance.now() - take.startedAt < MIN_MS) {
      this.#giveUp("Too short, so nothing was sent. Keep the microphone on while you speak.");
      return;
    }
    take.stop();
    this.#take = null;
    this.#enter("sending");
    const { signal } = this.#turn;
    try {
      const body = await toSpeech(await take.audio);
      if (signal.aborted) return;
      await ok(
        api.POST("/api/cameras/{camera_id}/talk", {
          params: { path: { camera_id: this.#cameraId } },
          headers: { "content-type": "audio/wav" },
          body,
          bodySerializer: (file) => file as ArrayBuffer,
          signal,
        }),
      );
      if (!signal.aborted) this.#enter("idle", "Sent.");
    } catch (e) {
      if (!signal.aborted) this.#enter("idle", describeRefusal(e), true);
    }
  }

  /** Throw away what is being said. A talk already being sent goes on. */
  discard(why = "Discarded. Nothing was sent."): void {
    if (this.#phase !== "idle" && this.#phase !== "sending") this.#giveUp(why);
  }

  /** End the talk, also one being sent: closing the request stops the camera. */
  stop(): void {
    if (this.#phase === "sending") this.#giveUp("Stopped.");
    else this.discard();
  }
}
