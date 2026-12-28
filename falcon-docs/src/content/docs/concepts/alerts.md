---
title: "Alerts"
status: draft
---

An alert tells you that a camera saw something you care about, or that Falcon
stopped watching.

Nothing is sent until you create a **rule**. The Alerts page offers one for
faults. Each user has their own rules,
channels and notifications.

## Rules

| Part | |
| --- | --- |
| Triggers | a review item, or one of the [faults](#faults) |
| Filters | cameras, groups, labels, zones, severities; empty means any |
| Arming modes | when it applies to review items, and to faults only with `faults_follow_arming` |
| Cooldown | no second notification of the same kind about the same camera within it |
| Quiet hours | recorded and sent to webhooks, but not pushed |

You get at most one notification for each review item or fault, from your
oldest matching rule.

**Arming** is one mode for the household: `home`, `away` or `off`, set by hand
or by a weekly schedule. A new install is `away`. `off` silences review items.
Faults come through in every mode, unless the rule sets `faults_follow_arming`:
then only in its arming modes, and never in `off`.

Times are at a fixed UTC offset: change the offset when daylight saving time
does.

## Faults

| Trigger | Raised when |
| --- | --- |
| `camera_offline` | a running camera sent no video for `camera_offline_seconds` (30 s) |
| `camera_online` | it is back after that |
| `recording_gap` | a camera sends video, and none was stored for 30 s |
| `storage_failure` | a store failed, or does not match the database |
| `footage_evicted` | footage was deleted early to make room |
| `replication_lag` | a replica is `replication_lag_seconds` behind (1 h) |

## Channels

| Channel | |
| --- | --- |
| Event stream | the web app and any API client, while connected; needs no setup |
| `web_push` | [this phone or browser](#phones-and-browsers), also while the app is closed |
| `unified_push` | your Android phone, through a UnifiedPush distributor such as ntfy. **Run your own**: messages are plain JSON inside TLS, with titles and ids, never images |
| `webhook` | your own service; needs the `admin` role |

A failed delivery is retried 10 times, from 10 s up to an hour apart. Any
answer in the 400s but 408, 425 and 429 fails at once, and so does a redirect.
`POST /api/alerts/test` sends a test.

## Phones and browsers

Open **Alerts** on the device and choose **Alert this device**. On an iPhone or
iPad (iOS 16.4 or later), add the app to the Home Screen first and open it from
there. Falcon must be reached over HTTPS.

- Messages go through the browser maker's push service: Apple, Google, Mozilla
  or Microsoft. It sees that the device is alerted, and when. **It cannot read
  the message**, which is encrypted for that browser.
- The server only sends requests out, so it need not be reachable from the
  internet. A firewall must let it reach `*.push.apple.com`,
  `fcm.googleapis.com`, `*.push.services.mozilla.com` and
  `*.notify.windows.com` on port 443.
- In quiet hours a message makes no sound.
- Signing out on the device ends it.

## Verify a webhook

`X-Falcon-Signature` is `t=<unix seconds>,v1=<hex>`. The hex is the
HMAC-SHA256 of `<t>.<raw body>`, keyed with the secret shown when the channel
was created.

1. Compute it over the raw body, before parsing.
2. Compare in constant time.
3. Refuse a `t` more than five minutes from your clock.
4. Ignore an `X-Falcon-Delivery` you have seen: a delivery can be repeated.

`falcon-alerts/examples/verify_webhook.rs` is a working receiver.
