#!/usr/bin/env bash
# Path filters for the PR tier (adr/0102): reads changed paths, one per
# line, on stdin and prints which gate groups they reach, as `key=true` or
# `key=false` lines a workflow appends to $GITHUB_OUTPUT, then a `checks=`
# line: the `--check` arguments that have vibe-check run those groups. Run by
# `mise run ci:changes`; asserted by `mise run ci:test`.
#
#   rust     fmt, clippy, the feature union, nextest, rustdoc, OpenAPI drift
#   ui       the ops UI (falcon-server/ui): typecheck, tests, build
#            and API-type drift
#   site     the docs site build (falcon-docs, docs, adr, the OpenAPI
#            document)
#   adr      decision records and their renderer
#   commits  the commit-message rule and its fixtures
#
# The checks of CI itself, of the issue forms and of the pull request's commit
# messages belong to no group and are always named.
#
# Conservative by construction: `rust` is the complement of a short list of
# paths known not to reach a Rust build, so a path nobody classified runs
# the Rust gates rather than skipping them. A change to CI itself
# (.github/, vibe-check.toml) or to the task interface (mise.toml) reaches
# every group.
#
# `--all` prints every group true without reading stdin: the master and
# release-PR tiers run everything.
set -euo pipefail

groups=(rust ui site adr commits)

# The ids of vibe-check.toml's checks, by group. vibe-check refuses an id it
# does not know, and changes_test.sh fails on a check no tier names.
always=(
  repo.actionlint repo.shellcheck repo.commits
  repo.command.ci-test repo.command.templates-check
)
declare -A checks=(
  [rust]="rust.fmt rust.test rust.docs repo.command.clippy
    repo.command.all-features repo.command.test-embed-ui repo.command.openapi"
  [ui]="js.install@falcon-server/ui js.test@falcon-server/ui
    repo.freshness.ui-check repo.freshness.ui-dist repo.freshness.ui-api-types"
  [site]="js.install@falcon-docs js.test@falcon-docs repo.freshness.site-build"
  [adr]="repo.command.adr-check repo.command.adr-test"
  [commits]="repo.command.commits-test"
)

declare -A hit=()
for g in "${groups[@]}"; do hit[$g]=false; done

all() { for g in "${groups[@]}"; do hit[$g]=true; done; }

if [[ ${1:-} == --all ]]; then
  all
else
  while IFS= read -r path || [[ -n $path ]]; do
    [[ -z $path ]] && continue
    case "$path" in
      .github/* | mise.toml | vibe-check.toml)
        all
        continue
        ;;
    esac

    # The OpenAPI document generates the ops UI's committed API types
    # (adr/0002) and the site's API reference (adr/0085), so a change to it
    # must run the UI's drift guard and the site build.
    case "$path" in
      falcon-server/ui/* | falcon-api/openapi.json) hit[ui]=true ;;
    esac
    case "$path" in
      falcon-docs/* | docs/* | docs | adr/* | falcon-api/openapi.json) hit[site]=true ;;
    esac
    case "$path" in
      adr/* | falcon-docs/scripts/*) hit[adr]=true ;;
    esac
    case "$path" in
      .convco | commits/* | hk.pkl) hit[commits]=true ;;
    esac

    # Paths no crate compiles, embeds, or reads in a test. The Rust gates
    # build the ops UI only to embed it, which the `ui` group's own build
    # already proves for a change to its sources; falcon-server's tests read
    # its `vendor/`. Markdown counts only at the root: a crate may
    # `include_str!` its own README as rustdoc.
    case "$path" in
      falcon-server/ui/vendor/*) hit[rust]=true ;;
      falcon-server/ui/*) ;;
      docs | docs/* | falcon-docs/* | adr/* | commits/* | .convco | hk.pkl) ;;
      LICENSE | cliff.toml | release-plz.toml | .gitignore) ;;
      */*) hit[rust]=true ;;
      *.md) ;;
      *) hit[rust]=true ;;
    esac
  done
fi

selected=("${always[@]}")
for g in "${groups[@]}"; do
  printf '%s=%s\n' "$g" "${hit[$g]}"
  if [[ ${hit[$g]} == true ]]; then
    read -r -d '' -a ids <<<"${checks[$g]}" || true
    selected+=("${ids[@]}")
  fi
done
printf 'checks=%s\n' "$(printf -- '--check %s ' "${selected[@]}" | sed 's/ $//')"
