---
title: "Camera compatibility program"
status: draft
---

> `falcon camera-test` and `falcon-camera-report/v1` were replaced by `falcon camera doctor`, `falcon camera verify` and `falcon-camera-report/v2` ([ADR 0048](/developer/decisions/0048-camera-doctor-and-the-camera-report-v2/)). The CLI, report fields, verdict and redaction rules are in [../reference/camera-report-v2.md](../reference/camera-report-v2.md), which wins where this page differs.

**Owns:** operator and community guidance for the tested-camera program (no source files)
**Related:** [../cameras/tested.md](../cameras/tested.md) (the data table), [../server/runtime.md](../server/runtime.md) (the `falcon camera doctor` CLI surface), [../stream/onvif.md](../stream/onvif.md) (the ONVIF client), [../stream/ingest.md](../stream/ingest.md), [../stream/supervision.md](../stream/supervision.md), [../configuration.md](../configuration.md) (`CameraConfig`), [../philosophy.md](../philosophy.md)

## Purpose

"Will this camera work with Falcon?" is the most common pre-purchase
question and the least answerable one from first principles. This page
defines the program that answers it with evidence: a machine-generated
compatibility report, a submission workflow, and the rules that keep the
resulting list worth trusting.

## Design

### Why the list exists

RTSP is a 1998 protocol with a permissive spec and thirty years of vendor
interpretation. In practice, cameras differ on things that decide whether
Falcon can record them at all:

- **Transport.** TCP-interleaved vs UDP; some firmware advertises both and
  only one works.
- **Parameter sets.** SPS/PPS in-band on every keyframe, in SDP only, or
  (worst) once at session start — which decides whether a mid-stream join
  or a reconnect can produce a decodable segment.
- **Keyframe interval.** Falcon cuts segments on keyframes
  ([../stream/recording.md](../stream/recording.md)); a camera with a 10 s
  GOP forces hard cuts against `max_segment_duration` (8 s) and produces
  non-keyframe-aligned segments.
- **Timestamps.** RTP clock behavior, wraparound handling, and whether
  PTS advances monotonically across a reconnect.
- **Codec profile.** Analysis decodes 8-bit H.264 on the CPU only, so
  H.264 High10 and H.265 are recorded but not analysed
  ([../cv/pipeline.md](../cv/pipeline.md) D7).
- **ONVIF conformance.** Claimed profile support and actual profile
  support are different quantities.

None of this is discoverable from a product page. A list of models that
have demonstrably worked, with the details that matter recorded, is worth
more than any amount of protocol documentation.

### The report

`falcon camera doctor` probes a camera and emits a single JSON document to
stdout — CLI surface, flags, and exit codes are owned by
[../server/runtime.md](../server/runtime.md) and are not duplicated here.
This page owns the **document format** and the rules for publishing it.

```json
{
  "schema": "falcon-camera-report/v1",
  "falcon_version": "0.4.1",
  "recorded_at": "2026-07-19T14:02:11Z",
  "device": {
    "manufacturer": "ExampleCorp",
    "model": "EC-2000",
    "firmware": "V5.7.3 build 240118",
    "hardware_id": "EC2000-A",
    "serial_hash": "3f2a91c4e7b05d18"
  },
  "stream": {
    "codec": "h264",
    "profile": "High",
    "bit_depth": 8,
    "width": 2560,
    "height": 1440,
    "framerate": 20.0,
    "bitrate_kbps": 4096,
    "keyframe_interval_frames": 40,
    "keyframe_interval_seconds": 2.0,
    "parameter_sets": "in_band",
    "transport": "tcp"
  },
  "onvif": {
    "reachable": true,
    "device_service": "http://<redacted>/onvif/device_service",
    "profiles": ["S", "T"],
    "audio": true,
    "audio_codec": "aac"
  },
  "result": {
    "status": "ok",
    "segments_written": 5,
    "duration_seconds": 30,
    "warnings": []
  }
}
```

Field contract:

| Field | Source | Required |
|---|---|---|
| `schema` | literal `falcon-camera-report/v1` | yes |
| `falcon_version` | compiled-in crate version | yes |
| `recorded_at` | RFC 3339 UTC | yes |
| `device.manufacturer`, `.model`, `.firmware`, `.hardware_id` | **ONVIF `GetDeviceInformation`** | yes |
| `device.serial_hash` | hashed ONVIF serial (below) | yes |
| `stream.codec`, `.profile`, `.bit_depth`, `.width`, `.height`, `.framerate` | parsed from the live bitstream (SPS), not from ONVIF claims | yes |
| `stream.bitrate_kbps` | measured over the probe window | yes |
| `stream.keyframe_interval_frames`, `.keyframe_interval_seconds` | observed across the probe window | yes |
| `stream.parameter_sets` | `in_band` \| `sdp_only` \| `session_start` | yes |
| `stream.transport` | `tcp` \| `udp` — the transport that actually worked | yes |
| `onvif.profiles` | ONVIF profile letters the device answered for | yes |
| `onvif.audio`, `.audio_codec` | ONVIF capabilities; `audio_codec` `null` when absent | yes |
| `result.status` | `ok` \| `degraded` \| `failed` | yes |
| `result.warnings` | machine-generated strings (e.g. `keyframe_interval_exceeds_max_segment_duration`) | yes (may be `[]`) |

The **`schema` field is what makes the list maintainable**: when a
future Falcon learns to probe something new, `falcon-camera-report/v2`
appears and old entries stay parseable and clearly marked as older
evidence.

Nothing that identifies a *site* belongs in the document: no RTSP URL, no
IP address, no hostname, no credentials. The `onvif.device_service` field
is redacted to its path by the CLI, and the submitter should confirm that
before posting.

### Serial hashing

Serial numbers are **hashed, never published in cleartext.** A serial is a
device identifier: combined with a model and a rough location it
contributes to identifying an individual's or organization's specific
installed hardware, and it is exactly the kind of field that turns a
helpful community list into a privacy leak. It is also the field vendors
use for warranty and support lookups.

Construction, pinned:

```
serial_hash = hex( SHA-256(
    b"falcon-camera-serial-v1" ||
    manufacturer || 0x00 ||
    model        || 0x00 ||
    serial
) )[0..16]
```

Sixteen hex characters (64 bits) of a domain-separated SHA-256 over the
manufacturer, model, and serial. Domain separation by the literal prefix
means the value is useless anywhere else; including manufacturer and model
means the same serial reused across two vendors does not collide.

Truncation to 64 bits is deliberate and sufficient: the hash exists to
**deduplicate submissions of the same physical unit**, not to authenticate
anything.

Stated honestly: this is **not** a strong anonymity guarantee. Serials
are frequently low-entropy and structured (a vendor prefix plus a
sequence), so anyone holding a candidate serial can confirm it by
recomputing the hash — the construction is unsalted precisely because
deduplication requires determinism. It raises the cost of casual
harvesting and it removes the cleartext identifier from a public
repository; it does not defeat a targeted check against a known serial.
Do not submit a report for a device whose serial you would not want
confirmable.

### Anti-fraud rules

The list's value is exactly its credibility, so the rules exist to make a
fabricated entry expensive rather than to pretend it is impossible.

1. **Reports must come from an actual `camera-test` run against real
   hardware.** Hand-authored JSON is not accepted, and a report that
   contains fields the CLI does not emit — or omits fields it always emits
   — is rejected on that basis alone.
2. **The ONVIF `GetDeviceInformation` fields are mandatory and machine-read,
   which is the whole point.** Manufacturer, model, firmware, hardware ID,
   and serial are *not* typed in by the submitter; they are read off the
   device. A submitter with no camera has to either fabricate a
   self-consistent ONVIF response or stand up a fake ONVIF endpoint —
   real work, and work that produces a `result.status` and
   `stream.*` block that must also be internally consistent with it.
3. **The bitstream fields must corroborate the ONVIF claims.** Resolution,
   codec, and profile are parsed from the SPS of the live stream, not from
   what the device says about itself. A report where the two disagree is
   either a fake or a genuinely interesting firmware bug — either way it
   gets scrutiny.
4. **Internal consistency is checked.** `keyframe_interval_seconds` must
   equal `keyframe_interval_frames / framerate`; `segments_written` must be
   plausible for `duration_seconds` at the observed keyframe interval;
   `recorded_at` must not predate the `falcon_version` release.
5. **`serial_hash` deduplicates.** Two reports for the same model with the
   same hash are the same unit; the newer one supersedes.

**What this does not do.** A determined person can read this page, run the
CLI against a simulated camera, and produce a plausible fake. That is
accepted. The goal is a cost gradient — trivially fabricating an entry
should not be possible, and the effort required to do it properly is
roughly the effort of just testing a real camera — plus a paper trail: a
fake entry is attached to a pull request, a GitHub account, and a
reviewable diff. There is no cryptographic attestation in the design and
none is planned; signing a report would require a key the submitter's
Falcon holds, which the submitter also controls, which attests nothing.

### Submission workflow

1. Run `falcon camera doctor` against the camera
   ([../server/runtime.md](../server/runtime.md)) and keep the JSON.
2. Check it for site-identifying data — the redaction is automatic, the
   confirmation is yours.
3. Verify your own report first — `falcon camera verify
   <report.json>` runs the same schema and consistency checks a reviewer
   will.
4. Open a pull request against [../cameras/tested.md](../cameras/tested.md):
   add one table row, and paste the full JSON in the PR description inside
   a fenced block. The **camera report issue template**
   (`.github/ISSUE_TEMPLATE/camera_report.yml`) carries the same checklist
   and is the route for a submitter who would rather not open a PR; a
   maintainer adds the row from it.
5. Put anything the report cannot capture — quirks, firmware versions
   that broke, a non-default `CameraConfig` setting the camera needed —
   in the camera report issue (or the PR description), not in the table.
   The table has no notes column: every cell is copied from a report
   field, and the row's **Codes** cell already names each `warn` and
   `fail` check.

What a reviewer checks (the first three are automated — run
`falcon camera verify <report.json>` over the pasted JSON,
[../server/runtime.md](../server/runtime.md)):

- `schema` is a recognized version and every required field is present.
- The ONVIF block is populated — a report with `onvif.reachable: false`
  can still be *informative*, but it does not qualify as verified and is
  marked as such.
- The consistency rules (anti-fraud rule 4) hold.
- The table row matches the JSON; no field was edited by hand between the
  two.
- No RTSP URL, IP, hostname, credential, or cleartext serial anywhere in
  the PR.
- Every `warn` check is in the row's **Codes** cell rather than dropped —
  a camera with a 10 s GOP is *supported* and *awkward*, and the list must
  say so.

Reviewers merge; they do not re-verify hardware. The list records that
someone ran the tool and what it said.

### Dependency: ONVIF

**The program could not start until `camera-test` shipped.** The chain is
now complete: Falcon's ONVIF Profile S client
([../stream/onvif.md](../stream/onvif.md)) implements
`GetDeviceInformation` — the load-bearing element of both the report
(every `device.*` field) and the anti-fraud story (rule 2) — and
`falcon camera doctor` ([../server/runtime.md](../server/runtime.md))
consumes it through the probe library
([../stream/probe.md](../stream/probe.md)). A version of `camera-test`
that asked the submitter to type in manufacturer and model would have
produced a list of self-reported claims, which is what the program exists
to replace; that version was never built. Sequence: ONVIF client (done) →
`camera-test` subcommand (done) → **submissions are open.** What no
tooling supplies is the hardware itself: the table fills only as reports
from real cameras arrive (V4).

## Decisions

- **D1 — Compatibility evidence is machine-generated, never
  self-reported.** Every field in the report comes from the device or the
  bitstream; the submitter contributes prose notes only, in the camera
  report issue or PR, never in the table. A list of
  hand-typed claims has the reliability of a forum thread, which is what
  the ecosystem already has too much of. Rejected: a web form or an issue
  template with free-text fields (cheap to build, worthless to trust).
- **D2 — Serials are hashed with a domain-separated truncated SHA-256,
  never published in cleartext.** Deduplication needs a stable identifier;
  privacy forbids the raw one. Truncation to 64 bits is sized for
  deduplication, which is the only job the value has. The construction's
  limits are documented rather than glossed (unsalted ⇒ confirmable
  against a known serial). Rejected: publishing serials (a straightforward
  privacy leak in a public repository), and salting per submission
  (breaks the deduplication the field exists for).
- **D3 — Anti-fraud is a cost gradient with a paper trail, not an
  attestation scheme.** Mandatory ONVIF-read fields plus cross-field
  consistency checks plus a reviewed pull request raise fabrication from
  "edit a table row" to "simulate a camera convincingly," and attach every
  entry to an accountable identity. Rejected: signed reports (the
  submitter controls the signing key, so the signature attests only that
  they ran the binary), and vendor certification (a program Falcon has no
  standing to run).
- **D4 — The table lives in the repository, not in a database or a
  wiki.** It is versioned, diffable, reviewable, and offline-readable, and
  it changes at the rate of a few rows a month. Rejected: a hosted
  database (infrastructure and moderation burden for a low-write dataset)
  and a wiki (no review gate, which is the mechanism D3 depends on).
- **D5 — Reports are versioned by `schema` and never retroactively
  rewritten.** An entry records what a specific Falcon version observed on
  a specific date. When probing improves, new reports carry a new schema
  version and old rows stay as older evidence, marked with the Falcon
  version that produced them. Rejected: normalizing old entries forward
  (invents data that was never measured).

## Assumptions

- **A1** — Cameras worth listing speak ONVIF. Devices that do not are not
  disqualified from working with Falcon, but they cannot produce a
  verified report and are marked unverified if listed at all.
- **A2** — One report characterizes one firmware version on one model.
  Vendors change behavior across firmware, so the firmware string is part
  of the identity of an entry, not a footnote.
- **A3** — Community submission volume is low (single-digit rows per
  month), so human review per submission is affordable and no automated
  validation *service* is needed. The mechanical half of the checklist —
  schema exactness, the rule-4 arithmetic, the redaction invariants — is
  automated as `falcon camera verify`
  ([../server/runtime.md](../server/runtime.md)), which the reviewer runs
  over the pasted JSON; the judgment half (does the row match the JSON,
  are warnings reflected in the Codes cell) stays human.

## Current deviations

- **V4 — The tested-camera table is empty.** No longer a tooling gap: the
  ONVIF client, `falcon camera doctor`, the report schema, and the
  `--verify` validator all exist (S74/S76) and **submissions are open**.
  What remains missing is the data itself —
  [../cameras/tested.md](../cameras/tested.md) still has no rows,
  because no report from real hardware
  has been submitted yet and rows are never fabricated (D1). Discharged by
  the first merged community submission, not by any code change.
