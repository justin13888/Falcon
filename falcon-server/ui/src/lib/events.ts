// The page's one connection to `GET /api/events/stream`. Screens and the
// notification centre listen to it by kind; it resumes from the last event it
// saw, so what happened while a phone slept arrives when it wakes.
import { type Readable, writable } from "svelte/store";

import type { Schemas } from "./api";
import { apiHeaders, onUnauthorized, token } from "./auth";
import { SseParser } from "./sse";

export type StreamEvent = Schemas["StreamEvent"];
export type EventKind = StreamEvent["kind"];
export type EventOf<K extends EventKind> = Extract<StreamEvent, { kind: K }>;
export type StreamStatus = "off" | "connecting" | "live" | "retrying";

/** The server sends a comment every 15 s; one this late has gone. */
const SILENCE_MS = 45_000;
const MAX_RETRY_MS = 30_000;

const status = writable<StreamStatus>("off");
/** Whether events are arriving. */
export const streamStatus: Readable<StreamStatus> = { subscribe: status.subscribe };

const listeners = new Map<EventKind, Set<(event: StreamEvent) => void>>();

/** Hear of every event of `kind` until the returned function is called. */
export function onEvent<K extends EventKind>(
  kind: K,
  listener: (event: EventOf<K>) => void,
): () => void {
  const heard = listeners.get(kind) ?? new Set();
  listeners.set(kind, heard);
  // Only events of `kind` are given to it, below.
  const added = listener as (event: StreamEvent) => void;
  heard.add(added);
  return () => heard.delete(added);
}

function deliver(data: string): void {
  let event: StreamEvent;
  try {
    event = JSON.parse(data) as StreamEvent;
  } catch {
    return;
  }
  for (const listener of listeners.get(event.kind) ?? []) listener(event);
}

/** Milliseconds before attempt `attempt` to connect again. */
export function retryDelay(attempt: number): number {
  return Math.min(MAX_RETRY_MS, 1_000 * 2 ** attempt);
}

/** Connect, and stay connected until the returned function is called. */
export function connectEvents(): () => void {
  let stopped = false;
  let lastId: string | null = null;
  let attempt = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let request = new AbortController();

  async function connect(): Promise<void> {
    const mine = new AbortController();
    request = mine;
    let silence: ReturnType<typeof setTimeout> | undefined;
    const heardFrom = () => {
      clearTimeout(silence);
      silence = setTimeout(() => mine.abort(), SILENCE_MS);
    };
    try {
      heardFrom();
      const response = await fetch("/api/events/stream", {
        credentials: "same-origin",
        cache: "no-store",
        signal: mine.signal,
        headers: {
          ...apiHeaders("GET", token(), false),
          accept: "text/event-stream",
          ...(lastId === null ? {} : { "last-event-id": lastId }),
        },
      });
      if (response.status === 401) onUnauthorized();
      if (!response.ok || response.body === null) throw new Error(`HTTP ${response.status}`);
      if (stopped) return;
      attempt = 0;
      status.set("live");
      const parser = new SseParser();
      const decoder = new TextDecoder();
      const reader = response.body.getReader();
      for (;;) {
        const { done, value } = await reader.read();
        if (done || stopped) break;
        heardFrom();
        for (const message of parser.push(decoder.decode(value, { stream: true }))) {
          if (message.id !== null) lastId = message.id;
          deliver(message.data);
        }
      }
    } catch {
      // Whatever ended it, it is started again below.
    } finally {
      clearTimeout(silence);
    }
    if (stopped) return;
    status.set("retrying");
    timer = setTimeout(() => {
      timer = undefined;
      void connect();
    }, retryDelay(attempt++));
  }

  /** A page shown again, or a network that came back, need not wait. */
  const wake = () => {
    if (stopped || timer === undefined || document.visibilityState !== "visible") return;
    clearTimeout(timer);
    timer = undefined;
    void connect();
  };

  status.set("connecting");
  void connect();
  document.addEventListener("visibilitychange", wake);
  window.addEventListener("online", wake);
  return () => {
    stopped = true;
    clearTimeout(timer);
    request.abort();
    document.removeEventListener("visibilitychange", wake);
    window.removeEventListener("online", wake);
    status.set("off");
  };
}
