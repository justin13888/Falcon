<!--
docs/ is the source of truth. If this changes behaviour, the document that
owns the affected files changes IN THIS PR — not in a follow-up. See
CONTRIBUTING.md.
-->

## What and why

<!-- What was wrong or missing, and why this is the right fix. Write for
someone reading `git log` in two years. -->

## Documentation

<!-- Which document owns the files this touches, and what changed in it.
"None — no behaviour change" is a valid answer for a pure refactor. If you
added a `pub` item, name the document that now owns it. -->

## Verification

<!-- The commands you actually ran and what they said. `mise run check` is
the gate; add `mise run features:check` when you touched a feature flag,
and the UI's `npm run check && npm test && npm run build` when you touched
falcon-server/ui (the committed dist must be rebuilt). -->

## Checklist

- [ ] `mise run check` passes
- [ ] Commits are atomic and Conventional — one concern each; the series is the history that gets kept
- [ ] A bug fix pushes a red test first, then the fix
- [ ] Decisions are recorded as `D<n>` in the owning doc, with the alternatives rejected
- [ ] Anything designed but unbuilt is a `V<n>` mapped to a slice in `SLICES.md`
- [ ] A new dependency is argued against `philosophy.md` T2
- [ ] `falcon-server/ui/dist` rebuilt if the frontend changed
