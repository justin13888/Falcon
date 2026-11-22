<!--
This PR is squash-merged under its TITLE, which becomes the one commit
master keeps and the changelog line. The title must be a Conventional
Commit, e.g. `fix(stream): refuse an empty device name`; mark a breaking
change with `!`. CI checks it. See CONTRIBUTING.md.

A decision changes only through an ADR in adr/, in this PR.
-->

## What and why

<!-- What was wrong or missing, and why this is the right fix. This
becomes the squash commit's body: write for someone reading `git log` in
two years. End with `Closes #N` for the issue it delivers. -->

## Decisions

<!-- The ADRs this adds or supersedes, or "None". -->

## Verification

<!-- The commands you actually ran and what they said. `mise run check` is
the gate; add `mise run features:check` when you touched a feature flag,
and the UI's `npm run check && npm test && npm run build` when you touched
falcon-server/ui (the committed dist must be rebuilt). -->

## Checklist

- [ ] The title is a Conventional Commit describing the whole change
- [ ] `mise run check` passes
- [ ] Commits are atomic and Conventional — one concern each; the series is what review reads
- [ ] A bug fix pushes a red test first, then the fix
- [ ] Every decision this makes is an ADR in `adr/` (new, or superseding an old one)
- [ ] A new dependency is argued against ADR 0031 (minimal dependencies, no unsafe code)
- [ ] `falcon-server/ui/dist` rebuilt if the frontend changed
