# Design philosophy

**Owns:** workspace design tenets and the dependency policy (conventions; no source files)
**Related:** [architecture](architecture.md) (the system these tenets produced), [core/errors](core/errors.md) (error conventions), [operations/testing](operations/testing.md) (testing conventions), [configuration](configuration.md)

## Purpose

The per-component documents record *what* was decided; this document fixes
*how* Falcon decides. It exists so that future changes — new integrations,
new dependencies, new scope — are argued against a stable set of tenets
instead of relitigating each choice from scratch. When a proposed change
conflicts with a tenet here, either the change is wrong or this document
must be amended first, in the same PR.

## Design

The tenets, in priority order when they conflict:

### T1 — UNIX philosophy, applied to a single binary

Falcon is one process that does one job: turn cameras into durable,
queryable, streamable footage and events. Composability happens at the
*protocol* boundary, not the process boundary: standard protocols out
(HLS, GraphQL, Prometheus, MQTT), standard protocols in (RTSP, ONVIF,
OIDC). Inside the process, each crate does one thing
([architecture](architecture.md) crate table) and components communicate
through events wherever a consumer is optional (architecture D4).
Falcon deliberately does **not** grow adjacent jobs — TLS termination,
user databases, vendor cloud integrations, firmware management,
notification delivery, host-level backup — that composable neighbors
(reverse proxy, OIDC issuer, vendor tools, automation platforms, the
operating system) already do well.

Two of those boundaries are worth stating in full, because they are the
ones most often proposed as features:

- **Notification delivery belongs to the automation layer.** Falcon emits
  events over MQTT and GraphQL subscriptions; Home Assistant and other
  automation consumers turn them into email, push, and SMS. Those
  consumers already own notification preferences, quiet hours, and device
  registries — the state that makes delivery *useful*. Growing an SMTP
  client would mean Falcon also owns delivery retries, bounce handling,
  and per-user notification state, which is a second product wearing the
  NVR's clothes. The accepted cost is that a deployment without an
  automation platform gets events and not alerts
  ([market-analysis](market-analysis.md)).
- **Filesystem snapshots and volume backups belong to the operating
  system.** An application that backs itself up is trusting the same
  process, disk, and failure domain it is meant to survive; ZFS/Btrfs
  snapshots, LVM, and volume-level backup tooling do not share that
  domain. Falcon's contribution is what only Falcon can provide:
  encrypted asynchronous replicas of segment objects
  ([storage/redundancy](storage/redundancy.md)) and a documented restore
  runbook ([operations/backup-restore](operations/backup-restore.md)).

### T2 — Minimal dependencies; every dependency earns its place

A dependency is taken when it covers a genuinely hard domain (RTSP
demuxing, ONNX inference, SQL, AEAD) and rejected when the need is a
bounded amount of plain code. Existing case law: the fMP4 muxer is
hand-written box arithmetic instead of an ffmpeg subprocess
([stream/recording](stream/recording.md) D3); the humantime subset is ~70
lines instead of the `humantime_serde` crate ([configuration](configuration.md)
D3); the ONVIF client is a minimal hand-rolled SOAP client — string-template
envelopes, quick-xml parsing — instead of a WSDL codegen stack
([stream/onvif](stream/onvif.md) D1,
[#1](https://github.com/justin13888/Falcon/issues/1)).
Corollaries: `unsafe_code = "forbid"` workspace-wide (a dependency that
demands unsafe glue is suspect), and no dependency is added for a single
call site that std can serve.

> **T2 is under active pressure and this is recorded, not hidden.**
> H.265 is now a first-class codec, and there is **no mature pure-Rust
> HEVC decoder**. A CPU H.265 decode fallback therefore likely requires
> FFI to ffmpeg or libde265 — C code, build complexity, and `unsafe`
> glue, which is precisely what this tenet's case law has so far
> refused. [cv/pipeline](cv/pipeline.md) D7 records this as an
> **explicitly open decision** with three candidates (ffmpeg FFI,
> libde265 FFI, NVDEC-only HEVC with no CPU fallback) and does not
> pre-decide among them. Neither does this document. The rule is the
> commitment: **whichever way D7 resolves, T2 is amended openly in the
> same PR** — if FFI is taken, this tenet states which crate, why the
> domain qualified as hard, and what the `unsafe_code` exception is
> scoped to; if the no-fallback option is taken, the tenet holds and the
> capability gap is documented instead. What is not permitted is the
> tenet quietly ceasing to describe the workspace.

### T3 — Right tool, pinned once

Technology choices are made per component, recorded as a D-number in the
owning doc with the rejected alternatives, and never silently relitigated.
Falcon does not reinvent wheels that are the actual product of another
project (databases, codecs, auth protocols) — it picks the best-fit one
and commits. The standing choices:

| Choice | Rejected | Owning decision |
|---|---|---|
| axum for HTTP | Salvo (OpenAPI moot for a GraphQL API) | [api/http](api/http.md) D4 |
| SQLite (WAL) + object storage | Postgres | [architecture](architecture.md) D3 |
| Pure remux, no transcoding | ffmpeg pipelines, hardware encode | [stream/recording](stream/recording.md) D3, D6 |
| `retina` for RTSP | ffmpeg subprocess | [stream/ingest](stream/ingest.md) D2 |
| `ort`/ONNX for inference | — (framework-agnostic model format) | [cv/detection](cv/detection.md) |
| GraphQL (async-graphql) | REST+OpenAPI | [api/graphql](api/graphql.md) |
| `chrono` for time | `jiff` | [core/ids-and-time](core/ids-and-time.md) D5 |
| `zeroize`-backed `SecretKey` | `secrecy` | [storage/encryption](storage/encryption.md) D8 |
| Plain HLS for live latency; LL-HLS planned and tracked, but explicitly not this design generation | WebRTC, LL-DASH | [stream/hls](stream/hls.md) D1, D5 |
| NVDEC-primary decode backend with CPU fallback, for analysis only | CPU-only decode; any encoder | [cv/pipeline](cv/pipeline.md) D6 |

**Hardware decode does not reopen the no-transcoding rule.** The decode
backend abstraction (NVDEC primary, CPU fallback) is a standing tool
choice, and it decodes keyframes *for analysis* — object detection, face
recognition, and the luma motion gate. No decoded pixel is ever
re-encoded, and no decoded output reaches storage or a player. The
recording path remains pure remux ([stream/recording](stream/recording.md)
D3, D6). Falcon has no encoder, in software or in hardware, and acquiring
a decoder does not give it one.

### T4 — Opinionated defaults, loud failures; options only without a decisive winner

Where one option is decisively right, Falcon ships it with no knob:
`deny_unknown_fields` config, fail-closed model SHA verification, boot-time
DB `quick_check`, encryption AAD binding. A config key exists only when
deployments genuinely diverge (bind addresses, retention windows, model
paths) — never as an escape hatch from a decision we should have made.
Failure is loud and early: startup validation aborts, absent models warn
prominently, supervised task death takes the process down
(architecture D5). Documented support surfaces are also kept deliberately
narrow — e.g. exactly two supported reverse proxies
([operations/reverse-proxy](operations/reverse-proxy.md) D1) — because
every documented option is a combination that must stay tested.

### T5 — The error ladder

`thiserror` enums in every library crate; `eyre` only at the binary edge;
no general-purpose error bag (`anyhow`) anywhere. Specified in
[core/errors](core/errors.md) C1/D2.

## Decisions

- **D1 — Tenets are ordered.** When minimal-dependencies (T2) conflicts
  with right-tool (T3) — "should we write it or take the crate?" — the
  tie-breaker is whether the domain is *hard* (protocol correctness,
  crypto, codecs: take the crate) or merely *tedious* (bounded plain code:
  write it). When opinionation (T4) conflicts with composability (T1),
  protocol surfaces stay standard and the opinions live in what Falcon
  ships as defaults.
- **D2 — Case law over abstraction.** Each tenet cites concrete decided
  instances rather than abstract principles alone, so applying a tenet to
  a new case starts from precedent.

## Assumptions

- **A1** — The audience is home/SMB-scale self-hosters and integrators;
  operational simplicity (one binary, one volume, zero external services)
  outranks horizontal scalability (architecture D2, D3).

## Current deviations

None.
