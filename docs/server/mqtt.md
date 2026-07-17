# MQTT publisher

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

On **every** connect (so a restarted broker or HA regains them), the
publisher emits retained discovery configs under
`{mqtt.ha_discovery_prefix}` (default `homeassistant`), three entities per
configured camera grouped under one HA device (`falcon_{camera_id}`), all
gated on the availability topic:

- `binary_sensor` **Motion** (`device_class: motion`) — Falcon publishes
  only ON edges; HA turns it off after `off_delay: 30` s
  (`HA_OFF_DELAY_SECONDS`).
- `binary_sensor` **Person** (`device_class: occupancy`) — ON when a
  detection's label is `person`, same `off_delay`.
- `sensor` **Camera state** — reads the retained state topic via
  `value_template: {{ value_json.state }}`.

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
network-trusted, [../api/http.md](../api/http.md) A2.)

### The publisher task

`run_publisher` (`falcon-server/src/mqtt.rs`) is one supervised task
([wiring.md](wiring.md)) owning a `rumqttc::AsyncClient` + event loop:

- **Availability**: Last Will `offline` (retained); `online` published on
  every ConnAck; best-effort `offline` on graceful stop.
- **Reconnection lives inside the task** — broker flaps are expected
  operation, exactly like camera flaps (architecture D5): connection
  errors log, back off 5 s, and retry; only cancellation (or bus close)
  ends the task. An unreachable broker never affects recording, health,
  or shutdown — pinned by the smoke-test variant that boots with
  `mqtt.broker` pointing at a dead port.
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

## Assumptions

- **A1** — The broker is operator-provided (mosquitto, EMQX, HA's add-on);
  Falcon never embeds one (philosophy T1).
- **A2** — Plain TCP to the broker on a trusted network segment, matching
  the reverse-proxy trust model; TLS-to-broker support is not implemented
  until someone needs an off-LAN broker.
- **A3** — Camera entities in HA come from the config file's camera set at
  boot; cameras added at runtime via GraphQL appear after a restart
  (config is the identity source of truth, [wiring.md](wiring.md)).

## Current deviations

None.
