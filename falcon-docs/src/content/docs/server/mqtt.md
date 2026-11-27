---
title: "MQTT publisher"
status: draft
---

**Owns:** `falcon-server/src/mqtt.rs`
**Related:** [../configuration.md](../configuration.md) (`[mqtt]`), [../core/event-bus.md](../core/event-bus.md) (the source of everything published), [../architecture.md](../architecture.md) (D8 — Home Assistant is the daily-driver surface), [wiring.md](wiring.md) (spawn), [../operations/deployment.md](../operations/deployment.md) (mosquitto in the dev stack)

## Purpose

Bridge the in-process event bus to an external MQTT broker so Home
Assistant and other automation consumers get near-real-time detections,
face matches, camera state, and system health — over a protocol built for
lossy, high-latency links (broker-side buffering, QoS redelivery, retained
state, Last Will availability).

## Design

### Topics and payloads (pinned; `{prefix}` = `mqtt.topic_prefix`)

| Topic | Payload (JSON unless noted) | Retained | Source event |
|---|---|---|---|
| `{prefix}/availability` | `online` / `offline` (text) | yes | connect / Last Will / graceful stop |
| `{prefix}/cameras/{camera_id}/detection` | `{id, at, camera_id, label, confidence, bbox}` | no | `DetectionEvent` |
| `{prefix}/cameras/{camera_id}/face_match` | `{id, at, camera_id, identity_id, identity_name, similarity}` | no | `FaceMatchEvent` |
| `{prefix}/cameras/{camera_id}/state` | `{at, camera_id, state, detail}` | **yes** (late subscribers see current state) | `CameraStateChanged` |
| `{prefix}/health/{component}` | `{at, component, status, detail}` | no | `SystemHealth` |
| `{prefix}/cameras/{camera_id}/motion/state` | `ON` (text) | no | any `DetectionEvent` (HA sensors only) |
| `{prefix}/cameras/{camera_id}/person/state` | `ON` (text) | no | `DetectionEvent` with `label == "person"` |

All publishes are **QoS 1** (at-least-once). `SegmentWritten` is
deliberately not published — a ~0.5 Hz/camera firehose with no automation
value — and `Lagged` is a local diagnostics marker. The mapping is the
pure function `map_event` (golden-tested); the payload shapes above are an
external contract.

### Home Assistant discovery (`mqtt.ha_discovery`, default on)

On **every** connect (so a restarted broker or HA regains them) **and on
every runtime change to the camera set** (A3 — the publisher holds a
`tokio::sync::watch` receiver of the live `(camera_id, name)` list, sent by
the runtime camera registry on every add, rebuild, or removal,
[wiring.md](wiring.md)), the
publisher emits retained discovery configs under
`{mqtt.ha_discovery_prefix}` (default `homeassistant`), three entities per
configured camera — four with `audio.enabled = true` — grouped under one HA
device (`falcon_{camera_id}`), all gated on the availability topic:

- `binary_sensor` **Motion** (`device_class: motion`) — Falcon publishes
  only ON edges; HA turns it off after `off_delay: 30` s
  (`HA_OFF_DELAY_SECONDS`).
- `binary_sensor` **Person** (`device_class: occupancy`) — ON when a
  detection's label is `person`, same `off_delay`.
- `sensor` **Camera state** — reads the retained state topic via
  `value_template: {{ value_json.state }}`.
- `binary_sensor` **Sound** (`device_class: sound`) — ON when an audio
  classification crosses `audio.confidence_threshold`, same ON-edge +
  `off_delay: 30` s contract as Motion (D3). Published to
  `{prefix}/cameras/{camera_id}/sound/state` (`ON`, text, not retained),
  sourced from `AudioEvent` ([../cv/audio.md](../cv/audio.md)); the
  structured twin rides `{prefix}/cameras/{camera_id}/audio_event`
  (`{id, at, camera_id, label, confidence}`, QoS 1, not retained).
  **Both the discovery entry and the topics are emitted only when
  `audio.enabled = true`** — the audio subsystem is disabled by default,
  and a disabled subsystem must not leave a permanently-off entity in the
  operator's HA device.

**Live view does not ride MQTT** — MQTT discovery cannot carry a stream
URL. The documented HA pairing is a generic camera per Falcon camera:

```yaml
# Home Assistant configuration.yaml
camera:
  - platform: generic
    name: Front door
    stream_source: https://falcon.example.com/streams/<camera_id>/master.m3u8
```

(`stream_source` uses `server.public_origin`; the `/streams/*` surface is
network-trusted, [../api/http.md](../api/http.md) A2. List the hostname
Home Assistant uses, `falcon.example.com` here, in `server.allowed_hosts`,
or the stream request gets `403`.)

**Removal clears retained state.** When a camera leaves the set, the
publisher diffs the new list against its mirror of the last one
(`removed_camera_ids`) and publishes an **empty retained payload** to each
of the removed camera's discovery config topics
(`ha_discovery_clear_messages` — the MQTT idiom for deleting a retained
message, so HA drops the device) **and** to its retained
`{prefix}/cameras/{camera_id}/state` topic
(`retained_state_clear_message`, D6). Adds and renames need no diff: the
full discovery set is simply re-emitted, which is idempotent over retained
topics.

### The publisher task

`run_publisher` (`falcon-server/src/mqtt.rs`) is one supervised task
([wiring.md](wiring.md)) owning a `rumqttc::AsyncClient`; it spawns the
event loop into a **dedicated child task** (`run_eventloop`, joined on
exit) that polls exclusively:

- **Two tasks, deliberately.** `eventloop.poll()` is not cancel-safe as a
  `select!` branch — rumqttc clears its write buffer only after the whole
  frame is written, so a poll cancelled mid-write by another arm winning
  the race would re-transmit a partial frame and corrupt the MQTT stream.
  The eventloop task therefore owns polling with nothing racing it, and
  reports ConnAck / PubAck / connection errors back over a small mpsc; the
  publisher's select loop keeps the cancel-safe arms — cancellation, the
  event bus, the camera watch, and that status channel — and owns the
  client.
- **Availability**: Last Will `offline` (retained); `online` published on
  every ConnAck; **best-effort `offline` on graceful stop** — while the
  connection is live the eventloop task keeps polling through a short
  bounded window (2 s, ended early by the broker's ack) so the goodbye
  actually reaches the wire; with no live connection the wait is skipped
  entirely and the Last Will speaks instead.
- **Reconnection lives inside the eventloop task** — broker flaps are
  expected operation, exactly like camera flaps (architecture D5):
  connection errors log, back off 5 s, and retry; only cancellation (or
  bus close) ends the publisher. An unreachable broker never affects
  recording, health, or shutdown — pinned by the smoke-test variant that
  boots with `mqtt.broker` pointing at a dead port.
- **Backpressure**: the client channel holds 64 in-flight publishes;
  enqueue failure drops the event with a debug log (the bus is already
  best-effort — completeness lives in the database, not the bridge).
- Credentials are env-indirect (`mqtt.password_env`,
  [../configuration.md](../configuration.md) D5), resolved by the
  composition root.

## Decisions

- **D1 — MQTT (rumqttc) as the automation bridge; not webhooks, not a
  custom HA integration.** MQTT is Home Assistant's native discovery
  mechanism and the de-facto automation bus; broker QoS + retained
  messages solve lossy-network delivery that webhooks (fire-and-forget
  HTTP) cannot, and one optional Rust dependency beats maintaining a
  second (Python) codebase for an HA-specific integration. GraphQL WS
  subscriptions remain the contract for interactive clients
  ([../api/graphql.md](../api/graphql.md) D4/D5).
- **D2 — QoS 1, dedupe by event `id`.** At-least-once fits an
  event-notification feed; consumers needing exactly-once dedupe on the
  UUID the payload carries (it is the DB row id). QoS 2's handshake cost
  buys nothing here.
- **D3 — ON-edge + HA `off_delay` for binary sensors.** Falcon publishes
  one ON per detection and never schedules OFFs — no timer state in the
  publisher, and a crashed publisher can't strand a sensor ON forever
  (availability + `off_delay` clear it). Rejected: publisher-side OFF
  timers.
- **D4 — Payload correctness is pure-function tested; no embedded broker
  in CI.** The risky integration path is *broker unavailability*, covered
  end-to-end by the unreachable-broker smoke variant; topic/payload shapes
  are golden-tested as pure functions. An in-process `rumqttd` dev-dep was
  rejected: a heavy, API-churning dependency to re-test what rumqttc's own
  suite already proves (protocol conformance). Manual end-to-end
  verification runs against the compose stack's mosquitto
  ([../operations/deployment.md](../operations/deployment.md)).

- **D5 — MQTT and GraphQL subscriptions are the only notification
  transports Falcon will ever ship. Email, SMS, and mobile push are pinned
  non-goals.** Falcon's job is to *emit events*, accurately and promptly,
  over two transports: MQTT for automation consumers (D1) and GraphQL WS
  subscriptions for interactive clients ([../api/graphql.md](../api/graphql.md)
  D4/D5). Turning an event into a notification is a different job, and
  Home Assistant and its peers already do it better — they own the user's
  notification preferences, quiet hours, per-person presence, and device
  registry, none of which Falcon has or should acquire. Shipping an SMTP
  client would mean owning delivery retries, bounce and complaint
  handling, and deliverability reputation; shipping mobile push would mean
  owning FCM/APNs credentials, device-token registration and expiry, and a
  first-party app to receive them ([ops-ui](ops-ui.md) D6 rules those
  out). Both would drag in per-user notification state — recipients,
  schedules, mute rules — into a product that deliberately has no user
  table ([../api/auth.md](../api/auth.md)). That is textbook
  adjacent-job growth, which [../philosophy.md](../philosophy.md) T1
  forbids. Note this **closes as a boundary what
  [../market-analysis.md](../market-analysis.md) currently scores as a
  competitive gap**: the absence of email/SMS/push is not a missing
  feature awaiting a slice, it is the shape of the product. Rejected:
  built-in SMTP, an SMS gateway integration, native push, and — already,
  per D1 — outbound webhooks.

- **D6 — Removal also clears the retained camera-state topic, not just
  discovery.** The `{prefix}/cameras/{id}/state` topic is retained so late
  subscribers see *current* state; for a deleted camera the retained value
  would be a permanent `disabled` lie. Clearing it is one more empty
  retained publish on the removal path. Discovery-config clears alone (the
  literal V2 wording) would leave that ghost behind. Rejected: leaving the
  state topic retained.

## Assumptions

- **A1** — The broker is operator-provided (mosquitto, EMQX, HA's add-on);
  Falcon never embeds one (philosophy T1).
- **A2** — Plain TCP to the broker on a trusted network segment, matching
  the reverse-proxy trust model; TLS-to-broker support is not implemented
  until someone needs an off-LAN broker.
- **A3** — Discovery configs track the live camera set, not a boot-time
  snapshot: they are re-emitted whenever a camera is added, updated, or
  removed at runtime, not only on broker connect. A camera created through
  GraphQL gets its HA device and three entities without a restart, and a
  removed camera's configs are cleared — the camera lifecycle that starts
  and tears down supervised task chains ([wiring.md](wiring.md)) is the
  same signal that drives discovery.

## Current deviations

None. *(V1 was discharged by S68: `map_event` maps `AudioEvent` to the
`audio_event` topic, `ha_state_messages` emits the sound ON edge, and the
**Sound** discovery entry is emitted gated on `audio.enabled` — the topic
gating is structural (with audio off, no `AudioEvent` ever reaches the
bus), and removal clears the sound config topic unconditionally so a
previous audio-enabled run leaves no ghost entity. Number retired, never
reused.)*

*(V2 was discharged by S70: discovery is no longer emitted only on broker
connect — a camera added or updated at runtime has its discovery entries
re-published immediately, and removing a camera clears its retained config
topics ([server/wiring](wiring.md)). Number retired, never reused.)*
