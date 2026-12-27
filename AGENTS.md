# Falcon

Falcon is a modern, open surveillance service. It ingests surveillance streams over RTSP and robustly encrypts, stores, streams with native integrations.

## Development Guidelines

- Pushing code: Pull requests merge by squash only (ADR 0024). The PR title must be a Conventional Commit; it becomes the one commit master keeps and the line the changelog is generated from. Commits inside a PR are still atomic and semantic, because they are what a reviewer reads.
- New features: Code implementation must be code-complete. Feature flag(s) must be modified when justified. When feasible, new features must be additive. Requirements are often missing context about the repository so all features must identify and finalize all technical ambiguity. Assert all decisions and standards-compliant behavior via the most appropriate testing method (e.g. property tests). When appropriate, each new group of feature should be demonstrated in some minimal example(s) in the appropriate crate's examples directory.
- Bug fixes: Correctness is strict. The offending code must be testable so refactor adjacent code to expose the internals for unit testing if required. Push strictly in order: red tests targetting failure case and asserting the correct invariants; implementation that addresses the red case with evidence the tests turned green.
- Framework documentation is intentionally curated and minimal. The API should be mostly self-documenting so documentation serve to fill in the gaps such as design decisions and highlighting the important concepts and design patterns for beginners.
- Tests: hermetic by construction. Nextest isolates each test in its own process, so never rely on shared state or test ordering, and never mask a flake with retries.
- Documentation: All documentation must be placed in `docs/` which intentionally tersely formatted in Markdown. It complements and provides high-level context complementing the API docs published with code.

## Decisions

- Architecture decisions live in `adr/` as Pkl records (`adr/NNNN-slug.pkl`) that amend the schema `adr/Adr.pkl`; there is no free prose.
- A decision changes only through an ADR in the same change: a new record, or a new record that supersedes the old one (`supersedes` on the new, `status = "superseded"` and `supersededBy` on the old). Never rewrite an accepted record's decision in place.
- Scaffold with `mise run adr:new -- 'Title'`; `mise run adr:render` renders the records into the docs site's Contributing > Decisions section.
- `docs/` explains and `adr/` decides: where they conflict, the ADR wins. Two hold for every change: minimal dependencies and no unsafe code (0031), and the error ladder (0032).

## Workspace

- The root is a Cargo and mise monorepo.
- Declare shared dependency versions under `[workspace.dependencies]`. Add a dependency to a member crate with `workspace = true` only when the crate consumes it.
- A module becomes a directory once it holds two independently-changing concerns or exceeds 400 lines excluding tests; tests move to a sibling `tests.rs`. `falcon-server/tests/module_bound.rs` fails on a module over the bound that its `EXCEPTIONS` list does not name with a reason (ADR 0084).

## Tooling

Use mise as the task interface:

```bash
mise run test          # correctness
mise run format:check  # formatting
mise run lint          # Clippy (hygiene lints stay at warn; correctness lints deny)
mise run coverage      # LLVM coverage
mise run features:check # every reachable feature combination
mise run docs:check    # rustdoc with warnings denied
mise run adr:check     # decision records against the schema and each other
mise run adr:test      # decision-record renderer and scaffolder tests
mise run commits:check # Conventional Commits over origin/master..HEAD
mise run hooks:install # hk git hooks (ADR 0025), launched through mise
```

Run `mise run check` before handing off changes.

Commits must follow Conventional Commits (i.e. semantic commits); the rule is `.convco`. convco enforces it through the hk `commit-msg` and `pre-push` hooks and CI's PR-title check; merge commits are exempt. Hooks run formatters on commit and checks on push, never tests: CI runs the tests.
