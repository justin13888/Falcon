# Server runtime: CLI, entrypoint, signals

**Owns:** `falcon-server/src/main.rs`, `falcon-server/src/cli.rs`, `falcon-server/src/signal.rs`
**Related:** [server/wiring](wiring.md), [configuration](../configuration.md), [core/observability](../core/observability.md), [core/shutdown](../core/shutdown.md), [operations/deployment](../operations/deployment.md)

## Purpose

The `falcon` binary is the only executable in the workspace. This document
pins its CLI surface, what each subcommand does (including runtime flavor
and observability setup), the signal-to-shutdown path, and the binary's
cargo features.

## Design

### CLI

Binary name `falcon` (`falcon-server/src/cli.rs:8-13`), built with clap
derive. One global option:

| Option | Env | Meaning |
|---|---|---|
| `--config <path>` / `-c` | `FALCON_CONFIG` | TOML config file; omitted ⇒ defaults + `FALCON_*` env overlay (`cli.rs:14-19`, [configuration](../configuration.md)) |

Subcommands (`cli.rs:24-35`; clap renders variants kebab-case):

| Subcommand | Behaviour | Tokio runtime | Logging |
|---|---|---|---|
| `serve` | load + validate config, init full observability, run [server/wiring](wiring.md) `run_server` until shutdown (`main.rs:29-36`) | **multi-thread** (`main.rs:32-34`) | `init(&cfg.observability)` — fmt + optional OTLP + Prometheus (`main.rs:31`) |
| `migrate` | load config, connect pool, apply embedded migrations, exit (`main.rs:38-49`) | **current-thread** (`main.rs:41-43`) | `init_minimal(&cfg.observability.log_filter)` (`main.rs:40`) |
| `config-validate` | load + validate config, print `config OK ({n} cameras, bind {bind})` (`main.rs:51-59`) | none | none |
| `generate-key` | print a base64 (standard alphabet) random 32-byte master key to stdout (`main.rs:61-66`); pairs with the `env` key vault ([storage/encryption](../storage/encryption.md)) | none | none |
| `camera-test` | probe one camera and print a structured JSON compatibility report to stdout (below) | **current-thread** | `init_minimal(&cfg.observability.log_filter)` |
| `healthcheck` | HTTP GET the server's own `/health/live`; exit `0` when live, nonzero otherwise (below) | **current-thread** | none |

Process-wide setup: `color_eyre::install()` runs first for all commands
(`main.rs:19`). Exit status is nonzero on any `eyre::Result` error.

For `serve`, observability initialization happens **before** the Tokio
runtime is built (`main.rs:31` precedes `main.rs:32`): logging is live for
everything wiring does, and panics during runtime construction are still
reported. See A2 for the OTLP caveat this ordering creates.

### `camera-test`

The community compatibility database is only as good as the reports feeding
it, and an operator should not have to hand-transcribe codec parameters out
of `ffprobe` output. `camera-test` probes a single camera and emits a
machine-readable report the operator can review and submit.

```
falcon camera-test --url rtsp://user:pass@10.0.0.5:554/Streaming/Channels/101 \
                   [--transport tcp|udp] [--timeout 15] \
                   [--onvif http://10.0.0.5/onvif/device_service] \
                   [--onvif-user admin --onvif-password-env FALCON_ONVIF_PASSWORD] \
                   [--no-onvif] [--redact/--no-redact] [--output report.json]
```

| Argument / flag | Default | Meaning |
|---|---|---|
| `--url <rtsp url>` | — | the stream to probe. Mutually exclusive with `--camera` |
| `--camera <id>` | — | probe a camera already declared in the config file, reusing its url and transport |
| `--transport <tcp\|udp>` | `tcp` | RTSP lower transport, matching `cameras.*.transport` ([configuration](../configuration.md)) |
| `--timeout <seconds>` | `15` | overall deadline for the whole probe |
| `--onvif <device service url>` | derived from the RTSP host (`http://{host}/onvif/device_service`) | ONVIF endpoint for `GetDeviceInformation` |
| `--onvif-user <name>` | — | ONVIF credentials; the password is env-indirect via `--onvif-password-env` ([configuration](../configuration.md) D5), never a CLI argument (process listings are world-readable) |
| `--no-onvif` | off | skip the ONVIF half; report RTSP findings only |
| `--redact` / `--no-redact` | `--redact` | strip credentials, host, and serial from the report before printing. On by default: the report's purpose is public submission |
| `--output <path>` | stdout | write the report to a file instead |

What it probes:

- **RTSP** — a DESCRIBE against the URL, then enough of the stream to
  characterize it: codec (and profile/level), resolution, framerate, and
  keyframe interval. Keyframe interval requires observing frames, not just
  the SDP, so the probe reads until it has seen two keyframes or the
  `--timeout` deadline expires; a stream that yields one keyframe inside
  the deadline reports the interval as unknown rather than guessing.
- **ONVIF** — `GetDeviceInformation` for manufacturer, model, firmware
  version, and serial number. These are the fields that make a report
  *attributable to a device*, which is the whole point of a compatibility
  database.

**The report format and the anti-fraud rules are not defined here.** They
are owned by [camera compatibility](../operations/camera-compatibility.md)
— schema, versioning, redaction guarantees, and what makes a submission
trustworthy. This document pins only the CLI surface that produces one.

Exit codes:

| Code | Meaning |
|---|---|
| `0` | probe succeeded; a report was emitted |
| `1` | usage or configuration error (bad arguments, unreadable config, unresolvable `--camera`) — no report |
| `2` | RTSP probe failed (connect refused, DESCRIBE rejected, auth failure, timeout) — no report |
| `3` | RTSP succeeded but ONVIF failed or was skipped — **a partial report is still emitted on stdout**, because an RTSP-only report is useful and many working cameras have no reachable ONVIF service |

Exit code `3` with output is deliberate: the operator gets the data,
the wrapper script sees the degradation, and neither has to parse the
report to learn which happened.

Like `migrate`, `camera-test` runs on the **current-thread** runtime (D2).
It is a single sequential probe of a single camera — one RTSP session, then
one SOAP call — with no concurrency to exploit and no per-camera task
chains; a multi-thread runtime would buy nothing and cost worker threads in
the constrained environments (a laptop on the camera's VLAN, a CI sandbox)
where this subcommand is actually run. It builds no storage stack, opens no
database, and starts no server: the probe is entirely outbound.

### `healthcheck`

The runtime image is distroless — no shell, no curl
([operations/deployment](../operations/deployment.md)) — so a container
`HEALTHCHECK` cannot be a shell probe against `/health/live`. The binary
probes itself instead: `healthcheck` issues one HTTP GET, prints nothing
on success, and exits `0` if the response status is `200`, nonzero
otherwise. It is written for exec-form invocation
(`HEALTHCHECK CMD ["/falcon", "healthcheck"]`) with no interpreter in the
path.

```
falcon [-c /etc/falcon/config.toml] healthcheck [--url http://127.0.0.1:3000/health/live]
```

| Argument / flag | Default | Meaning |
|---|---|---|
| `--url <url>` | derived from `server.bind` (below) | absolute URL to probe; overrides derivation for split binds, reverse-proxied setups, or diagnostics |
| `--timeout <seconds>` | `2` | combined connect + read deadline; exceeding it is a failure |

**URL derivation.** With no arguments the subcommand loads config through
the same global `--config` path and `FALCON_*` overlay the running process
used, takes `server.bind` ([configuration](../configuration.md)), and
probes `http://{host}:{port}/health/live` — no new config key, and no
argument the operator must keep in sync with the bind. A wildcard bind
host (`0.0.0.0`, `::`, or empty) is not a connectable address, so it is
rewritten to loopback (`127.0.0.1`, `::1`); the port is used verbatim.
This is what makes the probe work inside the container with zero extra
configuration: the image already carries the config the server booted
from, and the healthcheck reads the same key.

**The timeout is short by construction.** A healthcheck that hangs is
worse than one that fails — the orchestrator learns nothing while the
probe blocks, and a wedged process is precisely the case the check exists
to catch. Two seconds bounds connect and read together; a liveness
handler that cannot answer a static `200` inside that window is not live
in any operationally useful sense.

**It probes liveness, not readiness — deliberately.** `/health/ready`
performs real dependency checks and degrades to 503 when the disk
watermark trips, but readiness is an alert channel and explicitly **not**
a kill switch ([api/http](../api/http.md) D5): recording continues
best-effort while a monitor raises the condition. Wiring a container
healthcheck to readiness would convert that warning into a restart loop
exactly when the operator needs the process up to triage a full disk — the
server would be killed, restarted, fail readiness again, and be killed
again, while still holding the recordings the operator is trying to prune.
`/health/live` answers process liveness only, which is the restart signal.
Do not "fix" this by pointing the probe at `/health/ready`.

Like `migrate`, `healthcheck` runs on the **current-thread** runtime (D2):
one short outbound HTTP request has no concurrency to exploit, and
spinning up a worker pool per probe would tax a container that runs this
command every interval for the life of the process. It loads no storage
stack, opens no database, and initializes no logging — output goes to the
exit status, and the orchestrator captures nothing else.

Exit codes:

| Code | Meaning |
|---|---|
| `0` | `200` from `/health/live` — the process is live |
| `1` | usage or configuration error (unreadable config, malformed `--url`) |
| `2` | probe failed: connection refused, timeout, or a non-`200` status |

### Signal handling

`signal::install(shutdown)` (`falcon-server/src/signal.rs:6-16`) is
spawned by wiring on the shutdown root (`falcon-server/src/wiring.rs:41-44`)
and `select!`s over:

- `tokio::signal::ctrl_c()` (SIGINT / Ctrl-C, all platforms), and
- SIGTERM via `tokio::signal::unix` on unix (`signal.rs:18-25`); on
  non-unix targets this arm is `future::pending` — Ctrl-C only
  (`signal.rs:27-30`).

Whichever fires, it logs and calls `GracefulShutdown::trigger()`
(`signal.rs:15`), which cancels every child token and stops the axum
server gracefully ([core/shutdown](../core/shutdown.md),
[server/wiring](wiring.md) step 13). A second signal is not handled
specially — the orchestrator's kill timeout is the backstop.

### Cargo features (`falcon-server/Cargo.toml`)

| Feature | Forwards to | Effect |
|---|---|---|
| `dev-noauth` | `falcon-api/dev-noauth` | permits starting with `auth.enabled = false` ([api/auth](../api/auth.md)); without it wiring refuses (`falcon-server/src/wiring.rs:245-251`) |
| `cuda` | `falcon-cv/cuda` | enables `ort/cuda` GPU execution ([cv/detection](../cv/detection.md)) and, via falcon-cv's internal `nvdec` feature, the NVDEC decode probe/backend ([cv/pipeline](../cv/pipeline.md) D8). Runtime-dlopen only — building with it needs no CUDA SDK; the CUDA image variant turns it on ([operations/deployment](../operations/deployment.md)) |

Default features: none.

## Decisions

- **D1 — Subcommands over flags.** Operational verbs (`serve`, `migrate`,
  `config-validate`, `generate-key`, `camera-test`, `healthcheck`) are
  subcommands sharing one global
  `--config`, so CI and init containers reuse the same binary and config
  path (`migrate` as an init step, `config-validate` as a CI gate,
  `healthcheck` as the distroless image's `HEALTHCHECK`).
  Rejected: separate utility binaries (image bloat, drift).
- **D2 — Runtime flavor per workload.** `serve` gets the multi-thread
  runtime (per-camera chains, CV, HTTP in parallel); `migrate`,
  `camera-test`, and `healthcheck` get current-thread (one SQLite
  connection / one sequential camera probe / one short HTTP request, no
  concurrency to exploit);
  `config-validate` and `generate-key` build no runtime at all —
  they must work in constrained CI sandboxes.
- **D3 — `eyre`/`color-eyre` at the binary layer only.** Library crates
  return typed `thiserror` errors ([core/errors](../core/errors.md));
  only the binary flattens them into human-oriented reports.

## Assumptions

- **A1** — The process runs under an orchestrator (or interactive shell)
  that delivers SIGTERM/SIGINT for shutdown and restarts on exit
  ([architecture](../architecture.md) D5).
- **A2** — `init(&cfg.observability)` is callable outside a Tokio runtime.
  This holds trivially for the default (fmt + Prometheus) path; the OTLP
  branch (`install_batch(TokioRuntime)`,
  `falcon-core/src/observability.rs:162-171`) is only exercised when
  `observability.otlp_endpoint` is set and expects a runtime context —
  the ordering constraint belongs to
  [core/observability](../core/observability.md).
- **A3** — stdout is reserved for machine-readable subcommand output
  (`config-validate` summary, `generate-key` key material, the
  `camera-test` JSON report); logs go to the tracing subscriber, so a
  report can be piped without filtering. `healthcheck` writes nothing to
  stdout — its result is the exit status.
- **A4** — The host running `camera-test` has direct network reach to the
  camera on both RTSP and ONVIF ports. It is expected to be run from the
  Falcon host or a machine on the same VLAN, not through the reverse proxy.

## Current deviations

- **V2 — `camera-test` does not exist.** The CLI has four subcommands
  (`serve`, `migrate`, `config-validate`, `generate-key`); there is no
  probe, no report emission, and no `--onvif*` surface. The RTSP half is
  implementable today against the existing retina ingest, but the ONVIF
  half depends on **ONVIF Profile S support, which is not implemented**
  ([architecture](../architecture.md) D7) — so the subcommand either lands
  RTSP-only (always exiting `3`) or waits for the ONVIF client. The report
  format it must emit is likewise pending
  ([camera compatibility](../operations/camera-compatibility.md)).
- **V3 — `healthcheck` does not exist.** `cli.rs` defines no
  `healthcheck` variant, so there is no self-probe, no `server.bind`
  derivation, no `--url`/`--timeout` surface, and no HTTP client in the
  binary outside `serve`. The distroless runtime has no shell and no curl,
  so the container `HEALTHCHECK` and compose healthcheck designed in
  [operations/deployment](../operations/deployment.md) V5 cannot be
  expressed until this lands — V3 blocks that V2. Nothing else depends on
  it; the subcommand is implementable today against the existing
  `/health/live` route ([api/http](../api/http.md)).
