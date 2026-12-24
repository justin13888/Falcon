---
title: "Server runtime: CLI, entrypoint, signals"
status: draft
---

**Owns:** `falcon-server/src/main.rs`, `falcon-server/src/cli.rs`, `falcon-server/src/signal.rs`, `falcon-server/src/camera_test.rs`, `falcon-server/src/camera_test/*.rs`, `falcon-cli/src/remote.rs`, `falcon-cli/src/remote/*.rs`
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

Subcommands (`cli.rs:24-49`; clap renders variants kebab-case):

| Subcommand | Behaviour | Tokio runtime | Logging |
|---|---|---|---|
| `serve` | load + validate config, init full observability, run [server/wiring](wiring.md) `run_server` until shutdown (`main.rs:32-48`) | **multi-thread** (`main.rs:40-42`) | `init(&cfg.observability)` — fmt + optional OTLP + Prometheus (`main.rs:43-46`) |
| `migrate` | load config, connect pool, apply embedded migrations, exit (`main.rs:50-61`) | **current-thread** (`main.rs:53-55`) | `init_minimal(&cfg.observability.log_filter)` (`main.rs:52`) |
| `config-validate` | load + validate the bootstrap config, print `config OK (bind {bind})` | none | none |
| `config import <file>` | read a [`ConfigImport`](../configuration.md#runtime-settings-and-cameras) file (cameras and runtime settings, or an old single-file config), check all of it, then write it into the database (migrating first when `auto_migrate`), sealing each camera password; prints `imported {n} new and {m} updated cameras[ and the settings (revision {r})]`. A running server applies it within 10 s (adr/0046) | **current-thread** | `init_minimal_stderr(&cfg.observability.log_filter)` |
| `generate-key` | print a base64 (standard alphabet) random 32-byte master key to stdout (`main.rs:73-78`); pairs with the `env` key vault ([storage/encryption](../storage/encryption.md)) | none | none |
| `keys rotate --old-key-file PATH \| --old-key-env VAR` | re-wrap every data key from the old master key to the one `storage.encryption.key_vault` names (migrating first when `auto_migrate`), rewriting no footage; run with the server stopped; prints `re-wrapped {n} data key(s) from master key {old id} to {new id}; {m} already under {new id}` and fails when data keys under a third key remain (adr/0051) | **current-thread** | `init_minimal_stderr(&cfg.observability.log_filter)` |
| `store status`, `store adopt [STORE]`, `store init [STORE]` | show whether each configured store matches the database (exit nonzero when one does not), take a store over with its footage, or begin an empty one in place of a lost one (migrating first when `auto_migrate`); works beside a running server ([storage/identity](../storage/identity.md)) | **current-thread** | `init_minimal_stderr(&cfg.observability.log_filter)` |
| `backup verify [--read]`, `backup restore [--from STORE] [--snapshot NAME \| --footage-only]` | compare every replica with the database, or rebuild a lost server from one; both exit nonzero when anything is missing ([operations/backup-restore](../operations/backup-restore.md)) | **multi-thread** | `init_minimal_stderr(&cfg.observability.log_filter)` |
| `discover` | WS-Discovery multicast probe for ONVIF devices; prints a listing, or `[cameras.<label>]` TOML for `config import` with `--toml` (below) | **multi-thread** | none |
| `camera-test` | probe one camera and print a structured JSON compatibility report to stdout (below) | **current-thread** | `init_minimal_stderr(&cfg.observability.log_filter)` — logs to **stderr** so the stdout report pipes cleanly (A3) |
| `admin create <username>` | create a local account (admin by default) directly in the database after migrating; password from `--password-env VAR`, else asked for with echo off, or the first stdin line ([api/auth](../api/auth.md)) | **current-thread** | `init_minimal(&cfg.observability.log_filter)` |
| `login`, `logout`, `cameras`, `users`, `export` | administer a running server through its API ([below](#admin-commands-against-a-running-server)) | **current-thread** | none; warnings and progress go to stderr |
| `healthcheck` | HTTP GET the server's own `/livez` on the ops listener; exit `0` when live, nonzero otherwise (below, `main.rs:87-123`) | **current-thread** (`main.rs:113-115`) | none |

Process-wide setup: `color_eyre::install()` runs first for all commands
(`main.rs:21`). Exit status is nonzero on any `eyre::Result` error.

For `serve`, the Tokio runtime is built **first** and observability
initializes inside its context (`Runtime::enter`, `main.rs:40-46`): the
OTLP batch exporter spawns its worker onto the ambient runtime and `init`
refuses to install it outside one
([core/observability](../core/observability.md) A2). Logging is still live
for everything wiring does; a panic during runtime construction is
reported by `color_eyre`'s hook rather than the tracing subscriber.

### Admin commands against a running server

```
falcon login --server https://falcon.example.com alice
falcon cameras list
falcon export create Front --from 2026-12-01T08:00:00Z --to 2026-12-01T08:10:00Z --output front.mp4
falcon logout
```

These go through `falcon-client`, so they work from any machine that reaches
the server and are held to the caller's role and grants. They read neither
`--config` nor the database (adr/0077). `keys`, `models`, `backup`, `store`
and `admin` are the opposite: they run on the server's own machine and have
no API.

| Command | Does |
|---|---|
| `login USERNAME [--server URL] [--password-env VAR]` | sign in with a local account's password and save the session; without `--password-env` the password is asked for with echo off, or read from the first line of stdin |
| `logout` | end the session on the server, then delete it here |
| `cameras list \| show \| add \| update \| remove` | every camera setting has an option; zones, masks and recording modes do not. `remove` deletes the footage too, so it needs `--yes` |
| `users list \| show \| create \| update \| delete \| sign-out` | accounts; `users grant` and `users revoke` change the cameras an account may see, while camera-group grants stay in the API |
| `export create \| list \| show \| download \| delete` | [export jobs](../stream/hls.md). With `--output`, `create` waits for the job and downloads it; the file appears only once whole, with the mode the umask gives, or that of the file `--force` replaces |

- A camera or an account is named by its name or its id.
- `--json` prints the API's JSON.
- `--server URL` and `--token-env VAR` replace the saved session, for scripts
  and for OIDC accounts, which have no password. Do not name the variable
  `FALCON_*`: the server reads those as configuration.
- The session is in `falcon/session.json` under `$XDG_CONFIG_HOME` or
  `~/.config`, mode 0600, for up to `auth.session_ttl`. It is sent only to
  the server that issued it, and `--server` with another address is refused.
- Plain HTTP to another machine works with a warning on stderr.

Exit status: `0` done, `1` refused or failed with the server's reason on
stderr, `2` arguments clap rejects.

### `discover`

```
falcon discover [--timeout 4] [--target <host[:port]>]
                [--onvif-user U --onvif-password-env VAR] [--toml]
```

Finds ONVIF devices and, with credentials, turns them into configuration.
Falcon has spoken WS-Discovery since S74; nothing called it until this
subcommand, so adding a camera meant finding its IP by other means and
hand-writing an RTSP URL.

Two levels of answer, split by what each needs:

- **Without credentials** — what devices broadcast: source address, the
  `XAddrs` device-service URL, advertised scopes. Enough to learn a device
  exists and where its device service lives.
- **With credentials** — `GetDeviceInformation`, `GetProfiles`, and
  `GetStreamUri` for the first profile: the three calls that turn "something
  is at 192.0.2.10" into a config block that works when pasted. Nearly every
  camera refuses these unauthenticated, which is why `--toml` **requires**
  credentials rather than emitting a placeholder URL — a template that looks
  like configuration is worse than an error.

The password is env-indirect (`--onvif-password-env`), never an argument:
process listings are world-readable ([../configuration.md](../configuration.md) D5).

Enrichment is best-effort per device: one that refuses or times out still
appears, with the reason. Hiding unreachable devices would be worse than
useless — the unreachable one is usually the one being looked for.

**`--target` exists because multicast is unreliable in practice.** It does
not cross subnets, and managed switches routinely drop it; a camera on
another VLAN answers a directed probe and nothing else. When no device
answers, the subcommand says all of this rather than printing an empty list.

Any `user:pass@` a device inlines in the URI it returns is **stripped**
before output, in both modes: printing it would put a password in terminal
scrollback and, under `--toml`, in a config file.

### `camera-test`

> Replaced by `falcon camera doctor` and `falcon camera verify` ([../reference/camera-report-v2.md](../reference/camera-report-v2.md), ADR 0048): a multi-thread runtime, no configuration file read, and a v2 report. This section describes the removed command.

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
falcon camera-test --verify report.json
```

The flags of its replacement differ; they are listed in
[camera report v2](../reference/camera-report-v2.md#running-it).

| Argument / flag | Default | Meaning |
|---|---|---|
| `--url <rtsp url>` | — | the stream to probe. Inline `user:pass@` credentials are honored and stripped before the report is assembled (retina refuses userinfo URLs, and nothing site-identifying may reach the report). Mutually exclusive with `--camera`. A `synthetic://` URL selects the synthetic ingest ([server/wiring](wiring.md) matrix) — a hardware-free way to exercise the full report pipeline |
| `--camera <label>` | — | probe a camera declared in the `config import` file `--config` names (by its `[cameras.<label>]` label), reusing its url, transport, and `username`/`password_env` credentials (for both RTSP and ONVIF — the two are configured identically, [stream/onvif](../stream/onvif.md) D3) |
| `--transport <tcp\|udp>` | `tcp` | RTSP lower transport for `--url` probes, matching `cameras.*.transport` ([configuration](../configuration.md)) |
| `--timeout <seconds>` | `15` | overall deadline for the whole probe |
| `--onvif <device service url>` | derived from the RTSP host (`http://{host}/onvif/device_service`) | ONVIF endpoint for `GetDeviceInformation` |
| `--onvif-user <name>` | — | ONVIF credentials; the password is env-indirect via `--onvif-password-env` ([configuration](../configuration.md) D5), never a CLI argument (process listings are world-readable) |
| `--no-onvif` | off | skip the ONVIF half; report RTSP findings only |
| `--redact` / `--no-redact` | `--redact` | strip the ONVIF host from the report before printing (`onvif.device_service` becomes `scheme://<redacted>{path}`). On by default: the report's purpose is public submission. **Serials are hashed unconditionally** — `--no-redact` never reveals them ([camera compatibility](../operations/camera-compatibility.md) D2) |
| `--output <path>` | stdout | write the report to a file instead |
| `--verify <path>` | — | validate an existing report instead of probing: schema exactness (unknown or missing fields are rejected — anti-fraud rule 1), the cross-field consistency rules (rule 4), and the redaction/privacy invariants. Exit `0` when clean, `1` with the violations on stderr. This is the automated half of the reviewer checklist ([camera compatibility](../operations/camera-compatibility.md)) |

`--config` is only *required* for `--camera`, and there it names an
import file, not the bootstrap config: a `--camera` probe takes the file's
`[ingest]` (or the defaults). A `--url` probe builds no server stack and
runs on the built-in `[ingest]` defaults; its log filter comes from the
bootstrap defaults + `FALCON_*` overlay when they validate.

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
| `0` | probe succeeded; a report was emitted (or `--verify` passed) |
| `1` | usage or configuration error (bad arguments, unreadable config, unresolvable `--camera`, a `--verify` failure) — no report |
| `2` | RTSP probe failed (connect refused, DESCRIBE rejected, auth failure, timeout) — no report |
| `3` | RTSP succeeded but ONVIF failed or was skipped — **a partial report is still emitted on stdout**, because an RTSP-only report is useful and many working cameras have no reachable ONVIF service |

Exit code `3` with output is deliberate: the operator gets the data,
the wrapper script sees the degradation, and neither has to parse the
report to learn which happened. One caveat shared with every subcommand:
flags malformed enough to be rejected by the argument parser itself exit
with clap's own convention (`2`) before any probe runs — a wrapper that
must distinguish can rely on the absence of stdout output plus the usage
message on stderr.

Internally the subcommand is a thin driver
(`falcon-server/src/camera_test.rs`) over the probe library
([stream/probe](../stream/probe.md)); the report document, the serial-hash
construction, and the `--verify` rules live in
`camera_test/report.rs` / `camera_test/verify.rs` and are specified by
[camera compatibility](../operations/camera-compatibility.md).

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
`HEALTHCHECK` cannot be a shell probe against `/livez`. The binary
probes itself instead: `healthcheck` issues one HTTP GET, prints nothing
on success, and exits `0` if the response status is `200`, nonzero
otherwise. It is written for exec-form invocation
(`HEALTHCHECK CMD ["/usr/local/bin/falcon", "healthcheck"]`) with no
interpreter in the path.

```
falcon [-c /etc/falcon/config.toml] healthcheck [--url http://127.0.0.1:9464/livez]
```

| Argument / flag | Default | Meaning |
|---|---|---|
| `--url <url>` | derived from `server.ops_bind` (below) | absolute URL to probe; overrides derivation for remapped ports, reverse-proxied setups, or diagnostics |
| `--timeout <seconds>` | `2` | combined connect + read deadline; exceeding it is a failure |

**URL derivation.** With no arguments the subcommand loads config through
the same global `--config` path and `FALCON_*` overlay the running process
used, takes `server.ops_bind` ([configuration](../configuration.md)), and
probes `http://{host}:{port}/livez` — no argument the operator must keep
in sync with the bind. The ops listener binds before anything else is
wired, so the probe answers through a slow boot. A wildcard bind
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

**It probes liveness, not readiness — deliberately.** `/readyz` performs
real dependency checks and degrades to 503 when the database or storage is
unreachable, but readiness takes a replica out of rotation and is
explicitly **not** a kill switch ([api/http](../api/http.md) D5,
adr/0076): recording continues best-effort. Wiring a container healthcheck
to readiness would turn an unreachable bucket into a restart loop exactly
when the operator needs the process up to triage it. `/livez` answers
process liveness only, which is the restart signal. Do not "fix" this by
pointing the probe at `/readyz`.

Like `migrate`, `healthcheck` runs on the **current-thread** runtime (D2):
one short outbound HTTP request has no concurrency to exploit, and
spinning up a worker pool per probe would tax a container that runs this
command every interval for the life of the process. It loads no storage
stack, opens no database, and initializes no logging — output goes to the
exit status, and the orchestrator captures nothing else.

Exit codes:

| Code | Meaning |
|---|---|
| `0` | `200` from `/livez` — the process is live |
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
- **A2** — `init(&cfg.observability)` is callable outside a Tokio runtime
  only on the default (fmt + Prometheus) path. The OTLP branch — exercised
  when `observability.otlp_endpoint` is set — **requires** runtime context
  and fails with a typed error without one
  (`falcon-core/src/observability.rs:151-157`); `serve` satisfies it by
  building the runtime first and calling `init` under `Runtime::enter`
  (`main.rs:40-46`). The constraint is owned by
  [core/observability](../core/observability.md) A2.
- **A3** — stdout is reserved for machine-readable subcommand output
  (`config-validate` summary, `generate-key` key material, the
  `camera-test` JSON report); logs go to the tracing subscriber, so a
  report can be piped without filtering. `healthcheck` writes nothing to
  stdout — its result is the exit status.
- **A4** — The host running `camera-test` has direct network reach to the
  camera on both RTSP and ONVIF ports. It is expected to be run from the
  Falcon host or a machine on the same VLAN, not through the reverse proxy.

## Current deviations

None.
