// GraphQL access: POST /graphql with the in-memory bearer token, plus a
// minimal graphql-transport-ws subscription client (init → ack → subscribe →
// next*), same-origin relative URLs throughout (ops-ui.md A1). Ported from
// the pre-Svelte app.js; the reconnect policy (1 s → 30 s cap exponential
// backoff) and the events-are-DB-rows-first recovery rationale are unchanged
// (api/graphql.md A2).

import { onUnauthorized, token } from "./auth";

export async function gql<T>(query: string, variables?: Record<string, unknown>): Promise<T> {
  const headers: Record<string, string> = { "content-type": "application/json" };
  const bearer = token();
  if (bearer) headers["authorization"] = `Bearer ${bearer}`;
  const resp = await fetch("/graphql", {
    method: "POST",
    headers,
    body: JSON.stringify({ query, variables }),
  });
  if (resp.status === 401) {
    onUnauthorized();
    throw new Error("unauthorized");
  }
  const body = (await resp.json()) as { data?: T; errors?: { message: string }[] };
  if (body.errors?.length) throw new Error(body.errors[0]?.message ?? "graphql error");
  if (body.data === undefined) throw new Error("graphql response carried no data");
  return body.data;
}

export type SubscriptionStatus = "connecting" | "live" | "retrying";

/**
 * Subscribe over graphql-transport-ws. The bearer token rides the
 * `connection_init` payload because browsers cannot set headers on a
 * WebSocket handshake (api/auth.md "WebSocket authentication"). Returns a
 * stop function; on socket loss it reconnects with exponential backoff.
 */
export function subscribe<T>(
  query: string,
  onNext: (data: T) => void,
  onStatus: (status: SubscriptionStatus) => void,
): () => void {
  let stopped = false;
  let ws: WebSocket | null = null;
  let timer: ReturnType<typeof setTimeout> | null = null;

  const connect = (attempt: number) => {
    if (stopped) return;
    onStatus("connecting");
    const proto = location.protocol === "https:" ? "wss" : "ws";
    ws = new WebSocket(`${proto}://${location.host}/graphql`, "graphql-transport-ws");
    ws.onopen = () => {
      const bearer = token();
      const payload = bearer ? { Authorization: `Bearer ${bearer}` } : {};
      ws?.send(JSON.stringify({ type: "connection_init", payload }));
    };
    ws.onmessage = (msg: MessageEvent<string>) => {
      const frame = JSON.parse(msg.data) as {
        type: string;
        id?: string;
        payload?: { data?: T };
      };
      if (frame.type === "connection_ack") {
        onStatus("live");
        attempt = 0;
        ws?.send(JSON.stringify({ id: "sub", type: "subscribe", payload: { query } }));
      } else if (frame.type === "next" && frame.id === "sub" && frame.payload?.data !== undefined) {
        onNext(frame.payload.data);
      } else if (frame.type === "ping") {
        ws?.send(JSON.stringify({ type: "pong" }));
      }
    };
    ws.onclose = () => {
      if (stopped) return;
      onStatus("retrying");
      timer = setTimeout(() => connect(attempt + 1), Math.min(30_000, 1_000 * 2 ** attempt));
    };
  };

  connect(0);
  return () => {
    stopped = true;
    if (timer !== null) clearTimeout(timer);
    ws?.close();
  };
}
