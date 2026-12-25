# Contributing to Falcon

Falcon is AGPL-3.0-only. By contributing you agree your work is licensed
the same way.

## The one rule that surprises people

**`docs/` is the source of truth, and it changes first.**

Every source file in the workspace is owned by exactly one document — the
[ownership index](docs/README.md) is authoritative. If code and its owning
document disagree, the document wins: either the code is wrong, or the
document must be changed **in the same pull request** as the code.

So a behaviour change is not "code plus a doc update afterwards". It is one
change to a specification and its implementation together. A PR that
changes what Falcon does without touching the document that specifies it
will be sent back, and a PR that adds a `pub` item to a `lib.rs` with no
document owning it will be too.

Design decisions get a `D<n>` in the owning document, with the alternatives
that were rejected and why. Anything designed but not yet built is a
`V<n>` in that document's *Current deviations* register, mapped to a slice
in [`SLICES.md`](SLICES.md). This is how the corpus stays honest about the
gap between what is designed and what runs.

## Getting set up

```bash
mise install           # cargo tooling, node, pkl, hk, convco, taplo, biome
mise run hooks:install # the hk git hooks, launched through mise
mise run check         # format, lint, tests, docs — the pre-handoff gate
```

`rust-toolchain.toml` selects the compiler (latest stable); mise pins the rest. The web
frontend needs Node 22 (`mise run ui:build`), and a `falcon` built without
`--features falcon-server/embed-ui` serves a stub in its place.

| Task | Command |
|---|---|
| Correctness | `mise run test` |
| Formatting | `mise run format` / `mise run format:check` |
| Lints | `mise run lint` |
| Coverage | `mise run coverage` |
| Feature combinations | `mise run features:check` |
| Rustdoc | `mise run docs:check` |
| One commit message | `mise run commits:message FILE` (or stdin) |
| Commits on your branch | `mise run commits:check` |
| Commit-message rule fixtures | `mise run commits:test` |

Run `mise run check` before you open a PR. CI runs the same gates.

## Commits and merging

[Conventional Commits](https://www.conventionalcommits.org/), with the
types and scope form in [`.convco`](.convco). Merge commits are exempt,
recognised by git's merge state and by their parents, never by a `Merge `
subject: an ordinary commit or a PR title starting `Merge ` is refused.

**Pull requests merge by squash only** (ADR 0024). The PR title becomes
the single commit master keeps, and the changelog is generated from it, so
the title must be a Conventional Commit — `feat(stream): …`, `fix!: …` —
and CI checks it. The PR description becomes the commit body. Write both
for someone reading `git log` in two years: what changed and why, not
"Fix bug". Mark a breaking change with `!`.

**Commits inside a PR are still atomic and semantic.** One concern per
commit — a refactor and the behaviour change it enables are two commits,
not one — because the series is what a reviewer reads, even though master
keeps only the squash.

### Hooks

`mise run hooks:install` installs the [hk](https://hk.jdx.dev) hooks in
[`hk.pkl`](hk.pkl) (ADR 0025). They are fast by design and never run
tests; CI does.

| Hook | Runs |
|---|---|
| `commit-msg` | convco on the message |
| `pre-commit` | formatters in fix mode on staged files: rustfmt, taplo, biome (ops UI, docs site), `pkl format` (`adr/`) |
| `pre-push` | `cargo fmt --check`, clippy, `biome check`, `mise run commits:check`, `mise run adr:check` |

## Tests

Hermetic by construction. Nextest gives every test its own process, so
nothing may depend on shared state, on residue from another test, or on
ordering — and a flake is never masked with a retry.

For a **bug fix**, push in this order: a red test asserting the correct
invariant, then the fix, with evidence the test turned green. For a
**feature**, assert the decisions you are making, not just the happy path —
property tests where a rule should hold over a range of inputs. Where a
group of features has a natural demonstration, add a minimal example under
the owning crate's `examples/`.

## Rust conventions

- `unsafe_code = "forbid"` workspace-wide. A dependency that needs unsafe
  glue is a design discussion ([philosophy](docs/philosophy.md) T2), not a
  patch.
- `thiserror` in library crates; `eyre` only at the binary edge; no
  `anyhow` anywhere ([core/errors](docs/core/errors.md)).
- Shared dependency versions live in `[workspace.dependencies]`; a member
  crate takes one with `workspace = true` only when it actually consumes it.
- A module becomes a directory once it holds two independently-changing
  concerns or exceeds 400 lines excluding tests; its tests move to a
  sibling `tests.rs`. `falcon-server/tests/module_bound.rs` fails on a
  module over the bound that its `EXCEPTIONS` list does not name with a
  reason (`adr/0084`).
- New dependencies are argued against
  [philosophy](docs/philosophy.md) T2 in the PR: what hard domain it
  covers, and why plain code will not do.

## Submitting a tested camera

The compatibility table is the one part of this repository filled in by
users rather than maintainers, and it is currently **empty** — the tooling
shipped, the reports have not.

```bash
falcon camera doctor --url rtsp://… --sub-url rtsp://… --user admin --password-env CAM_PW --output report.json
```

Then open a PR against [`docs/cameras/tested.md`](docs/cameras/tested.md)
with one table row and the full JSON in the description. Use the camera
report issue template as a checklist. Reports are **never fabricated** and
reviewers do not re-verify hardware — the table records that someone ran
the tool and what it said, which is only worth anything if that stays true.
Verify your own report before submitting:

```bash
falcon camera verify report.json
```

The redaction is automatic and the confirmation is yours: check for RTSP
URLs, IPs, hostnames, and credentials before you paste. Serials are hashed
unconditionally. Full rules, including the anti-fraud consistency checks a
reviewer applies, are in
[operations/camera-compatibility](docs/operations/camera-compatibility.md); the report format is in
[reference/camera-report-v2](docs/reference/camera-report-v2.md).

## Security

Do not open a public issue for a vulnerability. See
[SECURITY.md](SECURITY.md).
