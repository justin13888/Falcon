---
title: "Alerts"
status: draft
---

**Owns:** `falcon-alerts/**`, `falcon-core/src/alerts.rs`, `falcon-core/src/alerts/**`, `falcon-api/src/routes/alerts.rs`, `falcon-api/src/routes/alerts/**`, `falcon-api/src/types/alerts.rs`, `falcon-server/src/wiring/wire_alerts.rs`
**Related:** [../core/event-bus.md](../core/event-bus.md) (`review_item`, `alert_notification`), [../db/schema.md](../db/schema.md) (migrations 0014, 0027), [../db/repositories.md](../db/repositories.md), [../core/observability.md](../core/observability.md) (`falcon_alerts_*`)

## Purpose

Tell a user, on their own devices, that a camera saw something they care
about, or that the system stopped watching, with no third-party push
service in the path (adr/0004). The decisions are in adr/0072.

## Design

```
analysis ──upsert──▶ PublishingReviewSink ──▶ review_items
                              │ publish review_item
                              ▼
  FaultMonitor ─────▶ AlertEngine (bus subscriber)
   ▲ CameraStats, system_health, footage_evicted, replication queue
                              │ rules × arming × grants × cooldown × dedup
                              ▼
         alert_notifications + alert_deliveries (one transaction)
                │ publish alert_notification          │ wake
                ▼                                     ▼
   event journal ─▶ GET /api/events/stream     OutboxWorker ─▶ webhook / UnifiedPush
                   (`alert`, owner only)        (lease, retry, backoff)
```

### Concepts

| Concept | Meaning |
|---|---|
| Rule | A user's choice of triggers, and a filter over them: cameras and camera groups (one filter, both empty for "any"; a group matches its members at evaluation, adr/0049), labels, zones, severities (review items only), each empty for "any"; the arming modes it fires in; a cooldown; optional quiet hours. |
| Trigger | What raises an alert: `review_item`, or one of the [faults](#faults). A rule that names none has `review_item` alone. |
| Arming | One household mode, `home`, `away` or `off`, set by hand or by a weekly schedule; the later of the two is in force. `off` silences review items, not faults. A fresh install is `away`. |
| Notification | One per user per review item or occurrence of a fault, raised by the user's oldest matching rule. A test notification has no rule or trigger. |
| Channel | Where a user's notifications go: a `webhook` (needs `admin`) or a `unified_push` endpoint. SSE needs no channel. |
| Delivery | One notification to one channel: `pending`, then `delivered` or `failed`. |

A time of day is minutes after local midnight (`0`–`1439`) at a fixed UTC
offset in minutes (`-1080`–`1080`): no time zone database is compiled in
(adr/0023), so a client moves the offset at a daylight-saving change.

### Faults

`FaultMonitor` checks every 5 s and puts each fault to the rules again
while it lasts, eviction at each pass, so a rule hears of it once it has
lasted as long as the rule asks.

| Trigger | Raised when | Over when |
|---|---|---|
| `camera_offline` | a running camera delivered no video for `camera_offline_seconds` (`10`–`86400`, default 30), whatever the cause | video arrives |
| `camera_online` | video arrives after an outage that long | |
| `recording_gap` | a camera delivers video, and none of it was stored for 30 s | footage is stored, or the camera restarts |
| `storage_failure` | a `storage:*` [health component](../core/event-bus.md) degrades, except the two of eviction | it recovers |
| `footage_evicted` | a disk or quota limit deleted footage early ([stream/retention](../stream/retention.md)) | that limit's health recovers, or degrades anew after a settings change |
| `replication_lag` | the oldest live operation a replica is owed is `replication_lag_seconds` old (`60`–`2592000`, default 3600); backfill does not count | it is under a minute old |

- Faults raise alerts in every arming mode, `off` included, unless the rule
  sets `faults_follow_arming`.
- `cameras` and `camera_groups` do not filter `storage_failure` and
  `replication_lag`, which concern every camera and reach any enabled
  account. Eviction is told through the first evicted camera the user may
  see.
- Whoever was told a camera is offline is told when it returns, whatever
  the cooldown. A rule for both triggers that said nothing of the outage
  says nothing of its end.
- A camera that is disabled, or restarting after a settings change, is not
  offline.

### Suppression

A matching rule stays silent when:

- its owner is disabled, or no longer granted the camera (`audience`);
- it notified of the same trigger within `cooldown_seconds`, for the same
  camera, or at all for `storage_failure`, `footage_evicted` and
  `replication_lag` (`cooldown`); a fault that outlasts the cooldown is
  told then;
- the user was already notified of the item or fault (`duplicate`), e.g.
  when an open item is written again.

Inside the rule's quiet hours a notification is recorded, streamed and sent
to webhooks, marked `quiet`, and **not** pushed over UnifiedPush.

### Delivery

| | Webhook | UnifiedPush |
|---|---|---|
| Body | `{"event":"alert.notification","delivery_id",…,"notification":{…}}` | `{"id","trigger","title","body","camera_id","review_item_id","quiet","test"}` |
| Headers | `X-Falcon-Event`, `X-Falcon-Delivery`, `X-Falcon-Signature` | `TTL: 86400`, `Urgency: high` (`low` when quiet) |

| Answer | Outcome |
|---|---|
| 2xx | delivered |
| 408, 425, 429, 5xx, network failure | retry after 10 s, doubling to 1 h, 10 attempts in all; a test notification's delivery fails at once |
| anything else, redirects included | failed at once |

A worker claims a due delivery by moving its `next_attempt_at` 60 s ahead,
so replicas sharing the database never send it concurrently. A worker that
stalls past the lease can repeat a send: treat `X-Falcon-Delivery` as an
idempotency key. Rules' deliveries are read before test ones, so test
notifications, which any viewer may send, never wait ahead of a real
alert. Notifications and deliveries are pruned after 30 days.

### Verifying a webhook

`X-Falcon-Signature: t=<unix seconds>,v1=<hex>` where `<hex>` is
HMAC-SHA256, keyed with the channel's secret (shown once, at creation),
over the bytes `<t>.<raw body>`. Recompute it over the raw body before
parsing, compare in constant time, and refuse a `t` more than five minutes
from your clock. `falcon-alerts/examples/verify_webhook.rs` is a worked
receiver.

### API

| Route | Permission | |
|---|---|---|
| `GET`/`POST /api/alerts/rules`, `GET`/`PUT`/`DELETE /api/alerts/rules/{rule_id}` | `view` | own rules; ungranted cameras and groups the owner may not see answer 404; a revoked camera is left out of `cameras` and counted in `withheld_cameras`, a deleted or hidden group likewise in `withheld_camera_groups` |
| `GET`/`POST /api/alerts/channels`, `DELETE /api/alerts/channels/{channel_id}` | `view`; `admin` for a webhook | secret answered only on create |
| `GET /api/alerts/notifications`, `GET /api/alerts/notifications/{notification_id}` | `view` | own, with each delivery's state |
| `POST /api/alerts/test` | `view` | a test through every channel |
| `GET /api/alerts/arming` / `PUT /api/alerts/arming` | `view` / `operate` | |

The event stream carries `review_item` events and `alert` events, the
latter only to their owner.

## Assumptions

- A1: The UnifiedPush distributor (e.g. ntfy) is self-hosted and trusted:
  messages are plain JSON over its TLS, not RFC 8291 encrypted, and hold
  titles and ids only, never images.

## Limitations

- **iOS:** there is no UnifiedPush on iOS, and background push needs APNs,
  which Falcon does not use (adr/0004). An iOS client is alerted only
  while it is in the foreground or holds `GET /api/events/stream` open.
  Pair an iPhone with a webhook to a service you run, or accept
  foreground-only alerts.
- Open faults are held in memory: one that spans a server restart is told
  again, cooldown permitting, and a camera's return is told only of an
  outage this process saw.
- No Web Push, FCM, APNs or email.
- A schedule is an hour off after a daylight-saving change until its offset
  is updated.
