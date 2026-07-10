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

Process-wide setup: `color_eyre::install()` runs first for all commands
(`main.rs:19`). Exit status is nonzero on any `eyre::Result` error.

For `serve`, observability initialization happens **before** the Tokio
runtime is built (`main.rs:31` precedes `main.rs:32`): logging is live for
everything wiring does, and panics during runtime construction are still
reported. See A2 for the OTLP caveat this ordering creates.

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
| `cuda` | `falcon-cv/cuda` | enables `ort/cuda` GPU execution ([cv/detection](../cv/detection.md)) |

Default features: none.

## Decisions

- **D1 — Subcommands over flags.** Operational verbs (`serve`, `migrate`,
  `config-validate`, `generate-key`) are subcommands sharing one global
  `--config`, so CI and init containers reuse the same binary and config
  path (`migrate` as an init step, `config-validate` as a CI gate).
  Rejected: separate utility binaries (image bloat, drift).
- **D2 — Runtime flavor per workload.** `serve` gets the multi-thread
  runtime (per-camera chains, CV, HTTP in parallel); `migrate` gets
  current-thread (one SQLite connection, no concurrency to exploit);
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
  (`config-validate` summary, `generate-key` key material); logs go to the
  tracing subscriber.

## Current deviations

- **V1** — `listenfd` is declared as a dependency
  (`falcon-server/Cargo.toml`) but never used: there is no socket
  activation / `systemfd` dev-reload support despite the dep being pulled
  into every build. Target: either wire `ListenFd::take_tcp_listener`
  into the bind path in [server/wiring](wiring.md) or drop the
  dependency.
