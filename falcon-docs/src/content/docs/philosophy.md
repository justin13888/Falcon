---
title: "Design philosophy"
status: draft
---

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

> **T2 held under pressure, and the outcome is case law (S63).** H.265
> became a first-class codec while there is **no mature pure-Rust HEVC
> decoder**, so a CPU HEVC decode fallback would have required FFI to
> ffmpeg or libde265 — C code, build complexity, and `unsafe` glue,
> precisely what this tenet's case law refuses.
> [cv/pipeline](cv/pipeline.md) D7 resolved it by **taking no dependency
> at all**: HEVC analysis is NVDEC-only, both in-process FFI candidates
> are rejected there on their own terms (argued separately from the old
> ffmpeg-*subprocess* rejections, which they do not disturb), and on a
> CPU-only deployment an H.265 camera records and streams but is loudly
> excluded from CV analysis — the capability gap is documented
> ([feature-inventory](feature-inventory.md)) instead of the tenet being
> weakened. Per the rule this note itself pinned, the no-FFI resolution
> means **T2 stands unamended**. The commitment carries forward to the
> next collision — the nvcuvid decode-session binding
> ([cv/pipeline](cv/pipeline.md) D8, V4) is scheduled through the same
> ceremony: if FFI or `unsafe` is ever taken, this tenet states which
> crate, why the domain qualified as hard, and what the `unsafe_code`
> exception is scoped to, in the same PR. What is not permitted is the
> tenet quietly ceasing to describe the workspace.
>
> **That collision is now live, and its premise has changed.** D8 recorded
> that no safe-Rust nvcuvid binding existed; that claim was an
> over-generalization from a two-crate survey and has been **withdrawn**
> there. The decision is therefore no longer "no tool exists" (a T2 case
> where you write it or go without) but "which tool, on what terms" (a T3
> case). The open survey D8 now carries deliberately includes
> **libavcodec consumed as a library** — which would cover GPU H.264,
> GPU H.265, *and* the CPU HEVC path D7 closed, with one dependency. That
> candidate does not contradict the ffmpeg rejections above: those were
> argued against ffmpeg as a *subprocess* in the recording path
> ([stream/recording](stream/recording.md) D3) and against FFI *for the
> CPU HEVC fallback alone* (D7). A library binding for analysis decode is
> a third question, and it gets argued on its own terms or not at all. No
> decode dependency is taken until that survey is decided by a maintainer;
> if one is, this tenet is amended in the same PR under the ceremony
> above.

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
| `jiff` for time | `chrono` (open RUSTSEC advisory; deprecated by Kynos and spargen) | [core/ids-and-time](core/ids-and-time.md) D5 |
| `zeroize`-backed `SecretKey` | `secrecy` | [storage/encryption](storage/encryption.md) D8 |
| Plain HLS for live latency; LL-HLS planned and tracked, but explicitly not this design generation | WebRTC, LL-DASH | [stream/hls](stream/hls.md) D1, D5 |
| NVDEC-primary decode backend with CPU fallback, for analysis only | CPU-only decode; any encoder | [cv/pipeline](cv/pipeline.md) D6 |
| HEVC analysis NVDEC-only; no CPU H.265 decode path | ffmpeg FFI, libde265 FFI (each argued in-process, on its own terms) | [cv/pipeline](cv/pipeline.md) D7 |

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
