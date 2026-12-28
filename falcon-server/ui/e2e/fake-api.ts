// A Falcon server for the screen tests: the built app served as
// falcon-server/src/ui.rs serves it, over an API held in memory and typed by
// the same schema the app is. Each test has its own, so none sees another's
// state. What the real server does with these requests is
// deploy/e2e's to prove.
import { randomUUID } from "node:crypto";
import { readFile } from "node:fs/promises";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { fileURLToPath } from "node:url";

import type { components } from "../src/api/schema";

type Schemas = components["schemas"];

const DIST = fileURLToPath(new URL("../dist/", import.meta.url));

// `content_security_policy` in falcon-server/src/ui.rs, without an issuer.
const CSP =
  "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; " +
  "media-src 'self' blob:; worker-src 'self' blob:; connect-src 'self'; frame-src 'self'; " +
  "object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'self'";

const TYPES: Record<string, string> = {
  js: "text/javascript",
  css: "text/css",
  svg: "image/svg+xml",
  png: "image/png",
  webmanifest: "application/manifest+json",
};

/** A 1x1 JPEG: enough for an `<img>` to load. */
const JPEG = Buffer.from(
  "/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAP//////////////////////////////////////////////////////" +
    "////////////////////////////////wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAAA//EABQQAQAA" +
    "AAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AN//Z",
  "base64",
);

export const PASSWORD = "correct horse";
export const SETUP_TOKEN = "setup-token";

const NOW = Date.now();
export const ago = (seconds: number): string => new Date(NOW - seconds * 1000).toISOString();

const id = (n: number): string => `0193a000-0000-7000-8000-${String(n).padStart(12, "0")}`;
export const FRONT = id(1);
export const YARD = id(2);
export const GROUP = id(10);
export const ALICE = id(20);
export const BOB = id(21);
export const PERSON_ITEM = id(30);

function camera(cameraId: string, name: string, over: Partial<Schemas["Camera"]> = {}) {
  const made: Schemas["Camera"] = {
    id: cameraId,
    name,
    url: `rtsp://${name.toLowerCase().replaceAll(" ", "-")}.lan/main`,
    transport: "tcp",
    state: "healthy",
    created_at: ago(9e5),
    updated_at: ago(9e5),
    has_credentials: true,
    zones: [],
    masks: [],
    settings: {
      substream_url: "rtsp://cam.lan/sub",
      onvif_events: false,
      motion_source: "luma",
      onvif_motion_hold_seconds: 10,
      onvif_max_alarm_seconds: 300,
      segment_duration_seconds: 4,
      llhls: true,
      part_duration_seconds: 0.5,
      motion_sensitivity: 0.002,
      motion_luma_threshold: 15,
      motion_cooldown_seconds: 10,
      detection_enabled: true,
      face_enabled: true,
      talkback_enabled: false,
    },
    ...over,
  };
  return made;
}

export function reviewItem(over: Partial<Schemas["ReviewItem"]> = {}): Schemas["ReviewItem"] {
  return {
    id: randomUUID(),
    camera_id: FRONT,
    severity: "alert",
    started_at: ago(600),
    ended_at: ago(560),
    labels: ["person"],
    label_scores: { person: 0.91 },
    zones: ["drive"],
    ...over,
  };
}

export function notification(
  over: Partial<Schemas["AlertNotification"]> = {},
): Schemas["AlertNotification"] {
  return {
    id: randomUUID(),
    user_id: ALICE,
    trigger: "review_item",
    camera_id: FRONT,
    title: "Person at Front door",
    body: "person in drive",
    labels: ["person"],
    zones: ["drive"],
    quiet: false,
    test: false,
    created_at: new Date().toISOString(),
    ...over,
  };
}

export function alertRule(input: Schemas["AlertRuleInput"], ruleId: string): Schemas["AlertRule"] {
  return {
    id: ruleId,
    name: input.name,
    enabled: input.enabled ?? true,
    triggers: input.triggers ?? ["review_item"],
    cameras: input.cameras ?? [],
    withheld_cameras: 0,
    camera_groups: input.camera_groups ?? [],
    withheld_camera_groups: 0,
    labels: input.labels ?? [],
    zones: input.zones ?? [],
    severities: input.severities ?? ["alert"],
    arming_modes: input.arming_modes ?? ["away"],
    faults_follow_arming: input.faults_follow_arming ?? false,
    camera_offline_seconds: input.camera_offline_seconds ?? 30,
    replication_lag_seconds: input.replication_lag_seconds ?? 3600,
    cooldown_seconds: input.cooldown_seconds ?? 60,
    quiet_hours: input.quiet_hours ?? null,
    created_at: ago(1),
    updated_at: ago(0),
  };
}

const account = (
  userId: string,
  username: string,
  role: Schemas["AccountRole"],
): Schemas["Account"] => ({
  id: userId,
  username,
  role,
  all_cameras: role === "admin",
  disabled: false,
  has_password: true,
  created_at: ago(9e5),
  updated_at: ago(9e5),
});

const SETTINGS: Schemas["Settings"] = {
  revision: 3,
  updated_at: ago(5000),
  ingest: {
    connect_timeout_seconds: 10,
    read_timeout_seconds: 10,
    max_consecutive_invalid_frames: 30,
  },
  detection: {
    enabled: true,
    analysis_fps: 5,
    analysis_lag_threshold_seconds: 1,
    analysis_fps_floor: 1,
    model_path: "models/yolo11n.onnx",
    model_sha256: null,
    input_size: 640,
    execution_provider: "auto",
    openvino_device: "AUTO",
    inference_threads: 0,
    max_batch: 8,
    max_regions_per_frame: 4,
    motion_frame_height: 180,
    motion_contrast_normalization: true,
    motion_calibration_seconds: 5,
    motion_lightswitch_fraction: 0.8,
    motion_static_time_seconds: 60,
    motion_min_frames: 2,
    confidence_threshold: 0.45,
    event_debounce_seconds: 5,
    review_gap_seconds: 10,
    decode_failure_threshold: 50,
    write_retry_capacity: 1000,
    write_retry_max_age_seconds: 300,
  },
  face: {
    enabled: false,
    detector_model_path: "models/face.onnx",
    embedder_model_path: "models/embed.onnx",
    match_threshold: 0.5,
    match_margin: 0.05,
    unknown_threshold: 0.3,
    match_frames: 3,
    min_face_size: 40,
    min_sharpness: 10,
    recognition_confidence: 0.7,
    memory_enabled: true,
    memory_retention_seconds: 86400,
    memory_max_faces: 200,
    detector_confidence: 0.6,
  },
  plates: {
    enabled: false,
    detector_model_path: "models/plate-detector.onnx",
    reader_model_path: "models/plate-reader.onnx",
    min_confidence: 0.9,
    match_frames: 3,
  },
  search: {
    enabled: false,
    image_model_path: "models/clip-image.onnx",
    text_model_path: "models/clip-text.onnx",
    vocabulary_path: "models/clip-vocabulary.txt",
  },
  descriptions: {
    enabled: false,
    vision_model_path: "models/smolvlm-vision.onnx",
    embeddings_model_path: "models/smolvlm-embeddings.onnx",
    decoder_model_path: "models/smolvlm-decoder.onnx",
    vocabulary_path: "models/smolvlm-vocabulary.json",
  },
  audio: {
    enabled: false,
    model_path: "models/audio.onnx",
    confidence_threshold: 0.5,
    max_batch: 8,
    event_debounce_seconds: 5,
    trigger_recording: false,
    trigger_classes: ["alarm"],
    trigger_cooldown_seconds: 30,
  },
};

const RECORDING: Schemas["RecordingSettings"] = {
  mode: "continuous",
  schedule: { utc_offset: "+00:00", windows: [] },
  continuous_days: 7,
  event_days: 30,
  quota_bytes: 0,
  pre_roll_seconds: 5,
  post_roll_seconds: 10,
};

/** A request the app made. */
export interface Received {
  method: string;
  path: string;
  query: URLSearchParams;
  body: unknown;
  csrf: boolean;
  contentType: string | undefined;
  /** Whether the app closed the request before it was answered. */
  abandoned: boolean;
  /** The `Authorization` header. */
  authorization: string | undefined;
  /** The `Last-Event-ID` header. */
  lastEventId: string | undefined;
}

interface Call extends Received {
  /** What the path pattern captured. */
  ids: string[];
}

class Refusal extends Error {
  readonly status: number;
  constructor(status: number, detail: string) {
    super(detail);
    this.status = status;
  }
}

/** Bytes that are not JSON. */
class Raw {
  readonly type: string;
  readonly bytes: Buffer;
  constructor(type: string, bytes: Buffer) {
    this.type = type;
    this.bytes = bytes;
  }
}

type Handler = (call: Call) => unknown;

export class FakeApi {
  // What a test sets before the app opens, or reads after.
  signedIn = true;
  /** Whether an identity provider, here `/issuer`, is set up. */
  oidc = false;
  /** Whether somebody is signed in at the identity provider. */
  issuerSession = false;
  /** Whether the pictures of review items are stored yet. */
  pictured = true;
  setupRequired = false;
  /** What a camera being talked to waits for before it has played it all. */
  played: Promise<void> = Promise.resolve();
  me: Schemas["Me"] = {
    id: ALICE,
    username: "alice",
    role: "admin",
    permissions: ["view", "operate", "admin"],
    all_cameras: true,
    cameras: [],
    credential: "session",
  };
  cameras = [
    camera(FRONT, "Front door", {
      zones: [
        {
          name: "drive",
          polygon: [
            [0.1, 0.5],
            [0.6, 0.5],
            [0.4, 0.9],
          ],
        },
      ],
    }),
    camera(YARD, "Yard", { state: "unhealthy", state_detail: "connection refused" }),
  ];
  groups: Schemas["CameraGroup"][] = [
    {
      id: GROUP,
      name: "Outside",
      position: 0,
      camera_ids: [YARD],
      created_at: ago(9e5),
      updated_at: ago(9e5),
    },
  ];
  review: Schemas["ReviewedItem"][] = [
    { item: reviewItem({ id: PERSON_ITEM }) },
    { item: reviewItem({ camera_id: YARD, labels: ["car"], label_scores: { car: 0.7 } }) },
  ];
  rules: Schemas["AlertRule"][] = [];
  channels: Schemas["AlertChannel"][] = [];
  notifications: Schemas["AlertNotification"][] = [];
  arming: Schemas["Arming"] = {
    effective_mode: "home",
    mode: "home",
    set_at: ago(5000),
    utc_offset_minutes: 0,
    schedule: [],
  };
  exports: Schemas["Export"][] = [];
  users = [account(ALICE, "alice", "admin"), account(BOB, "bob", "viewer")];
  grants: Record<string, { cameras: string[]; groups: string[] }> = {
    [BOB]: { cameras: [FRONT], groups: [] },
  };
  settings = structuredClone(SETTINGS);
  recording = structuredClone(RECORDING);
  identities: Schemas["FaceIdentity"][] = [
    { id: id(40), name: "Carol", created_at: ago(9e5), updated_at: ago(9e5) },
  ];
  detections: Schemas["DetectionEvent"][] = [
    {
      id: id(80),
      camera_id: FRONT,
      occurred_at: ago(300),
      label: "person",
      confidence: 0.9,
      bbox: [0, 0, 1, 1],
    },
    {
      id: id(81),
      camera_id: FRONT,
      occurred_at: ago(400),
      label: "license_plate",
      confidence: 0.95,
      bbox: [0, 0, 1, 1],
      plate: "AB12CDE",
    },
  ];
  matches: Schemas["FaceMatch"][] = [
    {
      id: id(43),
      camera_id: FRONT,
      identity_id: id(40),
      enrollment_id: id(44),
      identity_name: "Carol",
      similarity: 0.82,
      occurred_at: ago(400),
      bbox: [0, 0, 1, 1],
    },
  ];
  unassigned: Schemas["UnassignedFaceGroup"][] = [
    { faces: [{ id: id(41), sighting_id: id(42), camera_id: FRONT, seen_at: ago(700) }] },
  ];
  tokens: Schemas["ApiTokenInfo"][] = [];
  sessions: Schemas["SessionInfo"][] = [
    {
      id: id(50),
      transport: "cookie",
      created_at: ago(900),
      expires_at: ago(-9000),
      current: true,
    },
    {
      id: id(51),
      transport: "bearer",
      created_at: ago(950),
      expires_at: ago(-9000),
      current: false,
    },
  ];
  check: Schemas["CameraCheck"] = {
    verdict: "warn",
    main: {
      reachable: true,
      codec: "h264",
      width: 1920,
      height: 1080,
      framerate: 15,
      keyframe_interval_seconds: 2,
    },
    substream: null,
    checks: [
      { id: "rtsp_main", status: "pass", codes: [] },
      { id: "rtsp_sub", status: "warn", codes: ["substream_missing"] },
      { id: "onvif_device", status: "skip", codes: ["onvif_skipped"] },
    ],
  };
  /** Refuse the request `METHOD /path` with this status and sentence. */
  readonly refusals = new Map<string, [number, string]>();
  readonly received: Received[] = [];

  #server: Server;
  #streams = new Set<ServerResponse>();
  /** Every event sent, whose place in it, from 1, is its id. */
  #journal: string[] = [];
  /** The nonce of the authorization request being answered. */
  #nonce = "";

  constructor() {
    this.#server = createServer((request, response) => {
      this.#serve(request, response).catch((error: unknown) => {
        response.writeHead(500).end(String(error));
      });
    });
  }

  async start(): Promise<void> {
    await new Promise<void>((resolve) => this.#server.listen(0, "127.0.0.1", resolve));
  }

  get url(): string {
    return `http://127.0.0.1:${(this.#server.address() as AddressInfo).port}`;
  }

  async stop(): Promise<void> {
    const closed = new Promise((resolve) => this.#server.close(resolve));
    this.#server.closeAllConnections();
    await closed;
  }

  /** The last request to `METHOD /path`. */
  last(method: string, path: string): Received | undefined {
    return this.received.findLast((r) => r.method === method && r.path === path);
  }

  /** Whether the app is listening to the event stream. */
  get listening(): boolean {
    return this.#streams.size > 0;
  }

  /** Send an event to every open stream, and to those that resume from before it. */
  emit(event: Schemas["StreamEvent"]): void {
    const sequence = this.#journal.length + 1;
    const message = `id: ${sequence}\nevent: ${event.kind}\ndata: ${JSON.stringify(event)}\n\n`;
    this.#journal.push(message);
    for (const stream of this.#streams) stream.write(message);
  }

  /** End every open stream, as a restarting server does. */
  dropStreams(): void {
    for (const stream of this.#streams) stream.end();
    this.#streams.clear();
  }

  async #serve(request: IncomingMessage, response: ServerResponse): Promise<void> {
    const url = new URL(request.url ?? "/", "http://fake");
    if (url.pathname === "/ui" || url.pathname.startsWith("/ui/")) {
      await this.#serveApp(url.pathname, response);
      return;
    }
    const chunks: Buffer[] = [];
    for await (const chunk of request) chunks.push(chunk as Buffer);
    const bytes = Buffer.concat(chunks);
    const text = bytes.toString();
    const contentType = request.headers["content-type"];
    const form = contentType?.startsWith("application/x-www-form-urlencoded");
    const read = () => {
      if (contentType === "audio/wav") return bytes;
      if (text === "") return undefined;
      return form ? new URLSearchParams(text) : JSON.parse(text);
    };
    const received: Received = {
      method: request.method ?? "GET",
      path: url.pathname,
      query: url.searchParams,
      body: read(),
      csrf: request.headers["x-falcon-csrf"] !== undefined,
      contentType,
      abandoned: false,
      authorization: request.headers.authorization,
      lastEventId: request.headers["last-event-id"]?.toString(),
    };
    this.received.push(received);
    response.on("close", () => {
      received.abandoned = !response.writableEnded;
    });
    if (url.pathname === "/issuer/authorize") {
      response.writeHead(302, { location: this.#authorize(url.searchParams) }).end();
      return;
    }
    if (url.pathname === "/api/events/stream" && this.#known(received)) {
      response.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-store" });
      response.write(": connected\n\n");
      // As the server does: what came after the id it is told, or nothing.
      const heard = Number(received.lastEventId ?? this.#journal.length);
      for (const message of this.#journal.slice(heard)) response.write(message);
      this.#streams.add(response);
      response.on("close", () => this.#streams.delete(response));
      return;
    }
    try {
      const answer = await this.#answer(received);
      if (answer instanceof Raw) {
        response.writeHead(200, { "content-type": answer.type }).end(answer.bytes);
      } else if (answer === undefined) {
        response.writeHead(204).end();
      } else {
        response.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify(answer));
      }
    } catch (error) {
      if (!(error instanceof Refusal)) throw error;
      const problem = { type: "about:blank", status: error.status, detail: error.message };
      response
        .writeHead(error.status, { "content-type": "application/problem+json" })
        .end(JSON.stringify(problem));
    }
  }

  async #serveApp(path: string, response: ServerResponse): Promise<void> {
    const name = path.slice("/ui/".length);
    if (name !== "" && name !== "index.html" && !name.includes("..")) {
      const bytes = await readFile(DIST + name).catch(() => null);
      if (bytes !== null) {
        response
          .writeHead(200, {
            "content-type": TYPES[name.split(".").at(-1) ?? ""] ?? "application/octet-stream",
            "cache-control": "no-cache",
            ...(name === "sw.js" ? { "service-worker-allowed": "/ui" } : {}),
          })
          .end(bytes);
        return;
      }
    }
    const config = {
      authEnabled: true,
      version: "1.2.3",
      revision: "abc123",
      license: "AGPL-3.0-only",
      sourceUrl: "https://example.com/source",
      ...(this.oidc ? { issuer: `${this.url}/issuer`, audience: "falcon", clientId: "web" } : {}),
    };
    const shell = await readFile(`${DIST}index.html`, "utf8");
    response
      .writeHead(200, {
        "content-type": "text/html; charset=utf-8",
        "cache-control": "no-cache",
        "content-security-policy": CSP,
      })
      .end(shell.replace("__FALCON_UI_CONFIG__", JSON.stringify(config).replaceAll('"', "&quot;")));
  }

  /** Whether a request came with a session or with the issuer's token. */
  #known({ authorization }: Received): boolean {
    return this.signedIn || (this.oidc && authorization === `Bearer ${this.#token()}`);
  }

  /** The issuer's token, for the last sign-in it was asked for. */
  #token(): string {
    const part = (value: object) => Buffer.from(JSON.stringify(value)).toString("base64url");
    const claims = { sub: ALICE, email: "alice@example.com", nonce: this.#nonce };
    return `${part({ alg: "none" })}.${part(claims)}.signature`;
  }

  /** Where the issuer sends the browser back to: silently only once somebody signed in there. */
  #authorize(query: URLSearchParams): string {
    const back = new URL(query.get("redirect_uri") ?? "");
    back.searchParams.set("state", query.get("state") ?? "");
    if (query.get("prompt") === "none" && !this.issuerSession) {
      back.searchParams.set("error", "login_required");
    } else {
      this.issuerSession = true;
      this.#nonce = query.get("nonce") ?? "";
      back.searchParams.set("code", "code");
    }
    return back.href;
  }

  #answer(received: Received): unknown {
    const { method, path } = received;
    const refusal = this.refusals.get(`${method} ${path}`);
    if (refusal !== undefined) throw new Refusal(...refusal);
    const open =
      ["/api/setup", "/api/auth/login", "/readyz"].includes(path) || path.startsWith("/issuer/");
    if (!open && !this.#known(received)) throw new Refusal(401, "sign in first");
    // As the server does, for a caller who came with the session cookie.
    if (!open && this.signedIn && method !== "GET" && !received.csrf) {
      throw new Refusal(403, "no CSRF header");
    }
    for (const [pattern, handler] of this.#routes) {
      const [wanted, shape = ""] = pattern.split(" ");
      const match =
        wanted === method && new RegExp(`^${shape.replaceAll("*", "([^/]+)")}$`).exec(path);
      if (match) return handler({ ...received, ids: match.slice(1) });
    }
    throw new Refusal(404, `the fake has no ${method} ${path}`);
  }

  #find<T extends { id: string }>(rows: T[], wanted: string | undefined): T {
    const row = rows.find((r) => r.id === wanted);
    if (row === undefined) throw new Refusal(404, "not found");
    return row;
  }

  /** As the server's index does: names are compared exactly. */
  #refuseTakenName(name: string | null | undefined, renamed?: string): void {
    if (this.cameras.some((c) => c.name === name && c.id !== renamed)) {
      throw new Refusal(409, `another camera is named "${name}"; choose another name`);
    }
  }

  #remove<T extends { id: string }>(rows: T[], wanted: string | undefined): void {
    rows.splice(rows.indexOf(this.#find(rows, wanted)), 1);
  }

  #mark(call: Call, field: "bookmarked_at" | "false_positive_at"): Schemas["ReviewItem"] {
    const { item } = this.#reviewed(call);
    item[field] = call.method === "PUT" ? new Date().toISOString() : null;
    return item;
  }

  #reviewed({ ids }: Call): Schemas["ReviewedItem"] {
    const entry = this.review.find((e) => e.item.id === ids[0]);
    if (entry === undefined) throw new Refusal(404, "not found");
    return entry;
  }

  /** The review items a search asks for, by the filters the tests use. */
  #search({ query }: Call): Schemas["ReviewPage"] {
    const values = (name: string) => query.getAll(name);
    const matches = (wanted: string[], has: string[]) =>
      wanted.length === 0 || wanted.some((value) => has.includes(value));
    const flag = (name: string, on: boolean) =>
      query.get(name) === null || query.get(name) === String(on);
    return {
      items: this.review.filter(
        ({ item, reviewed_at }) =>
          matches(values("severity"), [item.severity]) &&
          matches(values("camera_id"), [item.camera_id]) &&
          matches(values("label"), item.labels) &&
          matches(values("zone"), item.zones) &&
          item.started_at >= (query.get("since") ?? "") &&
          item.started_at < (query.get("until") ?? "~") &&
          flag("reviewed", !!reviewed_at) &&
          flag("bookmarked", !!item.bookmarked_at) &&
          flag("false_positive", !!item.false_positive_at),
      ),
      next_cursor: null,
    };
  }

  /** Four minutes of footage, a hole, and four minutes more, up to a minute ago. */
  #timeline({ ids, query }: Call): Schemas["PlaybackTimeline"] {
    const to = Date.parse(query.get("to") ?? "");
    const recording = (n: number, startMs: number): Schemas["PlaybackRecording"] => ({
      recording_id: id(60 + n),
      started_at: new Date(startMs).toISOString(),
      status: "completed",
      segments: Array.from({ length: 4 }, (_, i) => ({
        segment_id: id(1000 + n * 100 + i),
        sequence: i,
        started_at: new Date(startMs + i * 60_000).toISOString(),
        duration_seconds: 60,
        size_bytes: 1000,
        is_keyframe_aligned: true,
      })),
    });
    return {
      camera_id: ids[0] ?? "",
      from: query.get("from") ?? "",
      to: query.get("to") ?? "",
      recordings: [recording(0, to - 15 * 60_000), recording(1, to - 5 * 60_000)],
      gaps: [],
      segment_count: 8,
      has_more: false,
      vod_playlist_url: `/streams/${ids[0]}/vod.m3u8?token=t`,
    };
  }

  #stills({ query }: Call): Schemas["Still"][] {
    const base = { camera_id: FRONT, width: 320, height: 180, size_bytes: 100 };
    const item = query.get("review_item_id");
    if (item !== null) {
      if (!this.pictured) return [];
      return [
        {
          ...base,
          id: id(70),
          kind: "snapshot",
          review_item_id: item,
          started_at: ago(600),
          ended_at: ago(600),
        },
      ];
    }
    const until = Date.parse(query.get("until") ?? "");
    const at = new Date(until - 4 * 60_000).toISOString();
    if (query.get("kind") === "thumbnail") {
      return [
        { ...base, id: id(71), kind: "thumbnail", label: "person", started_at: at, ended_at: at },
      ];
    }
    return [
      {
        ...base,
        id: id(72),
        kind: "preview",
        started_at: new Date(until - 5 * 60_000).toISOString(),
        ended_at: new Date(until - 60_000).toISOString(),
        tiles: {
          columns: 2,
          width: 160,
          height: 90,
          offsets_ms: [0, 60_000, 120_000, 180_000, 240_000],
        },
      },
    ];
  }

  readonly #routes: [string, Handler][] = [
    ["GET /readyz", () => ({ status: "ready", checks: { database: "ok", storage: "ok" } })],
    [
      "GET /issuer/.well-known/openid-configuration",
      () => ({
        authorization_endpoint: `${this.url}/issuer/authorize`,
        token_endpoint: `${this.url}/issuer/token`,
      }),
    ],
    [
      "POST /issuer/token",
      () => ({ access_token: "opaque", id_token: this.#token(), expires_in: 3600 }),
    ],
    ["GET /api/setup", () => ({ required: this.setupRequired })],
    [
      "POST /api/setup",
      ({ body }) => {
        const setup = body as Schemas["Setup"];
        if (setup.setup_token !== SETUP_TOKEN) throw new Refusal(403, "wrong setup token");
        this.setupRequired = false;
        return account(ALICE, setup.username, "admin");
      },
    ],
    [
      "POST /api/auth/login",
      ({ body }) => {
        const { password } = body as Schemas["Login"];
        if (password !== PASSWORD) throw new Refusal(401, "wrong username or password");
        this.signedIn = true;
        return { session_id: id(50), expires_at: ago(-9000), user: this.users[0] };
      },
    ],
    [
      "POST /api/auth/logout",
      () => {
        this.signedIn = false;
      },
    ],
    ["GET /api/me", () => this.me],
    ["PUT /api/me/password", () => undefined],
    ["GET /api/me/sessions", () => this.sessions],
    ["DELETE /api/me/sessions/*", ({ ids }) => this.#remove(this.sessions, ids[0])],
    ["GET /api/me/tokens", () => this.tokens],
    [
      "POST /api/me/tokens",
      ({ body }) => {
        const input = body as Schemas["CreateApiToken"];
        const created = { id: randomUUID(), created_at: ago(0), ...input };
        this.tokens.push(created);
        return { token: "falcon_secret", api_token: created };
      },
    ],
    ["DELETE /api/me/tokens/*", ({ ids }) => this.#remove(this.tokens, ids[0])],

    ["GET /api/cameras", () => this.cameras],
    [
      "POST /api/cameras",
      ({ body }) => {
        const { name, url } = body as Schemas["AddCamera"];
        this.#refuseTakenName(name);
        const added = camera(randomUUID(), name, { url });
        this.cameras.push(added);
        return added;
      },
    ],
    [
      "PATCH /api/cameras/*",
      ({ ids, body }) => {
        const { settings, credentials, clear_credentials, ...rest } =
          body as Schemas["UpdateCamera"];
        const changed = this.#find(this.cameras, ids[0]);
        this.#refuseTakenName(rest.name, changed.id);
        Object.assign(changed, rest);
        Object.assign(changed.settings, settings);
        if (credentials) changed.has_credentials = true;
        if (clear_credentials) changed.has_credentials = false;
        return changed;
      },
    ],
    ["DELETE /api/cameras/*", ({ ids }) => this.#remove(this.cameras, ids[0])],
    [
      "PUT /api/cameras/*/zones",
      ({ ids, body }) => Object.assign(this.#find(this.cameras, ids[0]), body),
    ],
    [
      "PUT /api/cameras/*/masks",
      ({ ids, body }) => Object.assign(this.#find(this.cameras, ids[0]), body),
    ],
    [
      "GET /api/cameras/*/live",
      ({ ids, query }) => ({
        camera_id: ids[0],
        stream: query.get("stream") ?? "sub",
        master_url: `/streams/${ids[0]}/${query.get("stream") ?? "sub"}/master.m3u8?token=t`,
        playlist_url: `/streams/${ids[0]}/playlist.m3u8?token=t`,
        token: "t",
        token_expires_at: ago(-600),
      }),
    ],
    [
      "POST /api/cameras/*/talk",
      async ({ ids, body }) => {
        if (!this.#find(this.cameras, ids[0]).settings.talkback_enabled) {
          throw new Refusal(422, "talk-back is off for this camera");
        }
        // What `speech` in falcon-api/src/routes/talk.rs takes, as the app writes it.
        const wav = body as Buffer;
        const head = Buffer.from("WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0", "latin1");
        if (!wav.subarray(8, 28).equals(head) || wav.readUInt16LE(34) !== 16) {
          throw new Refusal(400, "the audio must be 16-bit mono PCM at 8000 Hz");
        }
        if (wav.length === 44) throw new Refusal(400, "the WAV file has no audio");
        if (wav.length > 44 + 30 * 16_000) {
          throw new Refusal(400, "the audio is longer than 30 seconds");
        }
        await this.played;
      },
    ],
    ["POST /api/cameras/*/stream-token", () => ({ token: "t", expires_at: ago(-600) })],
    [
      "GET /api/cameras/*/recording",
      ({ ids }) => ({ camera_id: ids[0], settings: this.recording, stored: true }),
    ],
    [
      "PUT /api/cameras/*/recording",
      ({ ids, body }) => {
        this.recording = body as Schemas["RecordingSettings"];
        return { camera_id: ids[0], settings: this.recording, stored: true };
      },
    ],
    ["GET /api/cameras/*/timeline", (call) => this.#timeline(call)],
    [
      "GET /api/cameras/*/activity",
      ({ ids, query }) => ({
        camera_id: ids[0],
        from: query.get("from"),
        to: query.get("to"),
        bucket_seconds: 60,
        buckets: [
          {
            started_at: new Date(Date.parse(query.get("to") ?? "") - 240_000).toISOString(),
            motion_area: 0.2,
            labels: ["person"],
          },
        ],
      }),
    ],
    ["GET /api/cameras/*/snapshot", () => new Raw("image/jpeg", JPEG)],
    [
      "POST /api/cameras/*/exports",
      ({ ids, body }) => {
        const job: Schemas["Export"] = {
          id: randomUUID(),
          camera_id: ids[0] ?? "",
          ...(body as Schemas["CreateExport"]),
          status: "queued",
          created_at: ago(0),
        };
        this.exports.push(job);
        return job;
      },
    ],
    [
      "GET /api/exports",
      () => {
        // Each job is done by the time it is asked after again.
        const shown = structuredClone(this.exports);
        for (const job of this.exports) {
          job.status = "ready";
          job.size_bytes = 5_000_000;
          job.download_url = `/api/exports/${job.id}/download`;
          job.manifest_url = `/api/exports/${job.id}/manifest`;
        }
        return shown;
      },
    ],
    ["GET /api/exports/*/download", () => new Raw("video/mp4", Buffer.from("mp4"))],
    [
      "GET /api/exports/*/manifest",
      () => ({ manifest: "{}", public_key: "key", signature: "signature" }),
    ],
    ["DELETE /api/exports/*", ({ ids }) => this.#remove(this.exports, ids[0])],

    [
      "POST /api/discovery",
      () => [
        {
          address: "10.0.0.9:3702",
          device_url: "http://10.0.0.9/onvif/device_service",
          scopes: ["onvif://www.onvif.org/name/Garage"],
        },
      ],
    ],
    ["POST /api/camera-checks", () => this.check],

    ["GET /api/camera-groups", () => this.groups],
    [
      "POST /api/camera-groups",
      ({ body }) => {
        const { name, camera_ids } = body as Schemas["CameraGroupInput"];
        const group = {
          id: randomUUID(),
          name,
          position: 1,
          camera_ids,
          created_at: ago(0),
          updated_at: ago(0),
        };
        this.groups.push(group);
        return group;
      },
    ],
    [
      "PUT /api/camera-groups/*",
      ({ ids, body }) => Object.assign(this.#find(this.groups, ids[0]), body),
    ],
    ["DELETE /api/camera-groups/*", ({ ids }) => this.#remove(this.groups, ids[0])],

    ["GET /api/detections", () => this.detections],
    ["GET /api/audio-events", () => []],
    ["GET /api/stills", (call) => this.#stills(call)],
    ["GET /api/stills/*/image", () => new Raw("image/jpeg", JPEG)],
    ["GET /api/review/search", (call) => this.#search(call)],
    [
      "GET /api/review/summary",
      () => [{ day: new Date().toLocaleDateString("sv"), alerts: 2, detections: 0 }],
    ],
    ...(["PUT", "DELETE"] as const).flatMap((method): [string, Handler][] => [
      [
        `${method} /api/review/*/reviewed`,
        (call) =>
          Object.assign(this.#reviewed(call), {
            reviewed_at: method === "PUT" ? new Date().toISOString() : null,
          }),
      ],
      [`${method} /api/review/*/bookmarked`, (call) => this.#mark(call, "bookmarked_at")],
      [`${method} /api/review/*/false-positive`, (call) => this.#mark(call, "false_positive_at")],
    ]),

    ["GET /api/alerts/arming", () => this.arming],
    [
      "PUT /api/alerts/arming",
      ({ body }) => {
        const input = body as Schemas["SetArming"];
        this.arming.mode = input.mode;
        this.arming.effective_mode = input.mode;
        this.arming.schedule = input.schedule ?? this.arming.schedule;
        return this.arming;
      },
    ],
    ["GET /api/alerts/rules", () => this.rules],
    [
      "POST /api/alerts/rules",
      ({ body }) => {
        const rule = alertRule(body as Schemas["AlertRuleInput"], randomUUID());
        this.rules.push(rule);
        return rule;
      },
    ],
    [
      "PUT /api/alerts/rules/*",
      ({ ids, body }) => {
        const rule = this.#find(this.rules, ids[0]);
        return Object.assign(rule, alertRule(body as Schemas["AlertRuleInput"], rule.id));
      },
    ],
    ["DELETE /api/alerts/rules/*", ({ ids }) => this.#remove(this.rules, ids[0])],
    ["GET /api/alerts/channels", () => this.channels],
    ["GET /api/alerts/push-key", () => ({ public_key: "BP4z9KsN6nGRTbVYI" })],
    [
      "POST /api/alerts/channels",
      ({ body }) => {
        const input = body as Schemas["CreateAlertChannel"];
        if (input.kind === "webhook" && !this.me.permissions.includes("admin")) {
          throw new Refusal(403, "a webhook channel needs the admin permission");
        }
        const { keys: _keys, ...shown } = input;
        const channel = { id: randomUUID(), created_at: ago(0), ...shown };
        this.channels.push(channel);
        return { channel, secret: input.kind === "webhook" ? "whsec_shown_once" : null };
      },
    ],
    ["DELETE /api/alerts/channels/*", ({ ids }) => this.#remove(this.channels, ids[0])],
    ["GET /api/alerts/notifications", () => this.notifications],
    [
      "POST /api/alerts/test",
      () => {
        const sent = notification({ title: "Test notification", body: "", test: true });
        this.notifications.unshift(sent);
        this.emit({ kind: "alert", ...sent });
        return sent;
      },
    ],

    ["GET /api/users", () => this.users],
    [
      "POST /api/users",
      ({ body }) => {
        const { username, role } = body as Schemas["CreateAccount"];
        const user = account(randomUUID(), username, role);
        this.users.push(user);
        return user;
      },
    ],
    ["PATCH /api/users/*", ({ ids, body }) => Object.assign(this.#find(this.users, ids[0]), body)],
    ["DELETE /api/users/*", ({ ids }) => this.#remove(this.users, ids[0])],
    ["DELETE /api/users/*/sessions", () => undefined],
    [
      "GET /api/users/*/cameras",
      ({ ids }) => ({ camera_ids: this.grants[ids[0] ?? ""]?.cameras ?? [] }),
    ],
    [
      "GET /api/users/*/camera-groups",
      ({ ids }) => ({ group_ids: this.grants[ids[0] ?? ""]?.groups ?? [] }),
    ],
    ["PUT /api/users/*/cameras", ({ body }) => body],
    ["PUT /api/users/*/camera-groups", ({ body }) => body],

    [
      "GET /api/system/camera-health",
      () =>
        this.cameras.map((row): Schemas["CameraHealth"] => ({
          camera_id: row.id,
          name: row.name,
          state: row.state,
          state_detail: row.state_detail ?? null,
          measured_since: ago(3600),
          bitrate_bps: 2_100_000,
          fps: 14.9,
          gaps: { count: 2, total_seconds: 65, ongoing: false },
          last_footage_at: ago(3),
          decoder_lag: { mean_seconds: 0.1, p95_seconds: 0.25 },
          analysis_rate: { fps: 5, shed_steps: 0 },
        })),
    ],
    [
      "GET /api/system/health-events",
      () => [{ component: "database", status: "up", recorded_at: ago(4000) }],
    ],
    [
      "GET /api/system/storage-health",
      (): Schemas["StorageHealth"] => ({
        disks: [{ path: "/data", total_bytes: 1e12, available_bytes: 4e11 }],
        min_free_bytes: 5e9,
        disk_forecast: { outcome: "fills", fills_at: ago(-9e5) },
        cameras: [
          {
            camera_id: FRONT,
            name: "Front door",
            kept_bytes: 5e10,
            held_bytes: 0,
            quota_bytes: null,
            bytes_per_day: 2e10,
            warnings: [],
          },
        ],
      }),
    ],
    [
      "GET /api/audit-log",
      () => [
        {
          id: id(90),
          occurred_at: ago(50),
          actor: "alice",
          action: "camera.add",
          resource: "camera",
        },
      ],
    ],
    ["GET /api/settings", () => this.settings],
    [
      "PUT /api/settings",
      ({ body }) => {
        const input = body as Schemas["UpdateSettings"];
        if (input.revision !== this.settings.revision) {
          throw new Refusal(409, "the settings changed since they were read");
        }
        this.settings = { ...input, revision: input.revision + 1, updated_at: ago(0) };
        return this.settings;
      },
    ],

    ["GET /api/faces/identities", () => this.identities],
    [
      "PATCH /api/faces/identities/*",
      ({ ids, body }) => Object.assign(this.#find(this.identities, ids[0]), body),
    ],
    ["DELETE /api/faces/identities/*", ({ ids }) => this.#remove(this.identities, ids[0])],
    [
      "POST /api/faces/enrollments",
      ({ body }) => this.#enroll((body as Schemas["EnrollFace"]).name),
    ],
    ["GET /api/faces/matches", () => this.matches],
    ["GET /api/faces/unassigned", () => this.unassigned],
    ["GET /api/faces/unassigned/*/image", () => new Raw("image/jpeg", JPEG)],
    [
      "POST /api/faces/unassigned/enrollments",
      ({ body }) => {
        this.unassigned = [];
        return this.#enroll((body as Schemas["AssignFaces"]).name ?? "");
      },
    ],
  ];

  #enroll(name: string): Schemas["FaceIdentity"] {
    const identity = { id: randomUUID(), name, created_at: ago(0), updated_at: ago(0) };
    this.identities.push(identity);
    return identity;
  }
}
