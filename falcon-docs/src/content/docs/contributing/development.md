---
title: "Development"
status: draft
---

`CONTRIBUTING.md` in the repository has the rules for commits, hooks and pull
requests. This page is what to know beyond them.

## Set up

```bash
mise install
mise run hooks:install
mise run check          # every gate a pull request must pass
```

`mise tasks` lists the rest. The compiler version is in `rust-toolchain.toml`,
and mise pins every other tool.

## Run it

```bash
mkdir -p data           # the database and the footage; ignored by git
export FALCON_SERVER__PUBLIC_ORIGIN=http://localhost:3000
export FALCON_MASTER_KEY=$(cargo run -p falcon-server --bin falcon -- generate-key)
cargo run -p falcon-server --bin falcon --features dev-noauth -- serve
```

`dev-noauth` allows `auth.enabled = false`. Never ship such a build.

`deploy/dev/compose.yaml` adds a test RTSP camera, an OIDC provider,
Prometheus and an OpenTelemetry collector. A camera at `synthetic://cam` needs
nothing.

The web app is in `falcon-server/ui`. The server embeds it only when built with
`--features embed-ui`, after `mise run ui:build`; otherwise it serves a
placeholder.

## Where things are written down

| What | Where |
| --- | --- |
| How a crate works | its rustdoc: `cargo doc --workspace --no-deps --open` |
| Why it works that way | [decision records](/developer/decisions/), in `adr/` |
| How to run and use Falcon | these pages, in `docs/` |

A decision changes only through a record, in the same pull request:
`mise run adr:new -- 'Title'`. An accepted one is never rewritten, only
superseded.

## Generated files

| File | Regenerate with |
| --- | --- |
| `falcon-api/openapi.json` | `mise run openapi` |
| `falcon-server/ui` API types | `mise run ui:gen-api` |
| Decisions and API reference on this site | built with it: `mise run site:build` |

## Build size

Dependencies are built without debug information, and Falcon's own crates with
line tables only: with full debug information `target/` grew past 100 GB. For
variables in a debugger, set `CARGO_PROFILE_DEV_DEBUG=full`, or
`CARGO_PROFILE_TEST_DEBUG=full` for tests.
