#!/usr/bin/env bash
# The PR tier's path filters (changes.sh), asserted case by case. Run by
# `mise run ci:test`. Each case is a set of changed paths and the exact
# groups it must reach; every group not named must stay false.
set -euo pipefail

here="$(cd -- "$(dirname -- "$0")" && pwd)"
failures=0

expect() { # expect NAME "GROUPS..." PATH...
  local name=$1 want=$2
  shift 2
  local got
  got="$(printf '%s\n' "$@" | bash "$here/changes.sh" | sed -n 's/=true$//p' | tr '\n' ' ' | sed 's/ $//')"
  if [[ $got == "$want" ]]; then
    printf 'ok    %s\n' "$name"
  else
    printf 'FAIL  %s: wanted [%s], got [%s]\n' "$name" "$want" "$got"
    failures=$((failures + 1))
  fi
}

expect "rust source" "rust" falcon-core/src/lib.rs
expect "lockfile" "rust" Cargo.lock
expect "toolchain pin" "rust" rust-toolchain.toml
expect "crate README may be rustdoc" "rust" falcon-api/README.md
expect "SQL migration" "rust" falcon-db/migrations/0001_init.sql
expect "unclassified path runs rust" "rust" deploy/falcon.example.toml
expect "embedded ui vendor" "rust ui" falcon-server/ui/vendor/hls.min.js
expect "ui source only" "ui" falcon-server/ui/src/App.svelte
expect "openapi document generates the ui types and the site's API pages" "rust ui site" falcon-api/openapi.json
expect "docs prose" "site" docs/README.md
expect "docs site" "site" falcon-docs/astro.config.mjs
expect "adr record" "site adr" adr/0026-ci-tiers.pkl
expect "adr renderer" "site adr" falcon-docs/scripts/gen-adr.mjs
expect "commit rule" "commits" .convco
expect "commit fixtures" "commits" commits/fixtures/accept/feat.txt
expect "hooks" "commits" hk.pkl
expect "root markdown" "" README.md
expect "release config" "" cliff.toml release-plz.toml CHANGELOG.md
expect "no paths" ""
expect "workflow change runs everything" "rust ui site adr commits" .github/workflows/ci.yml
expect "task interface runs everything" "rust ui site adr commits" mise.toml
expect "union of groups" "rust ui site adr" falcon-core/src/lib.rs falcon-server/ui/src/main.ts falcon-docs/scripts/gen-adr.mjs README.md
expect "path with spaces" "rust" "falcon-core/tests/fixtures/a b.bin"

all="$(bash "$here/changes.sh" --all </dev/null | sed -n 's/=true$//p' | tr '\n' ' ' | sed 's/ $//')"
if [[ $all == "rust ui site adr commits" ]]; then
  printf 'ok    --all\n'
else
  printf 'FAIL  --all: got [%s]\n' "$all"
  failures=$((failures + 1))
fi

# The step of ci.yml that calls it, as a release PR runs it. GitHub refuses an
# output file with any line that is not `name=value`.
step="$(awk '/- id: groups/ {found = 1} found && /run: \|/ {body = 1; next} body && /^ {0,9}[^ ]/ {exit} body {print substr($0, 11)}' "$here/../workflows/ci.yml")"
out="$(mktemp)"
trap 'rm -f "$out"' EXIT
(cd "$here/../.." && FULL=false EVENT=pull_request HEAD_REF=release-plz-x SAME_REPO=true GITHUB_OUTPUT="$out" bash -c "$step") >/dev/null 2>&1
want="$(bash "$here/changes.sh" </dev/null)"
if [[ -n $want && "$(cat "$out")" == "$want" ]]; then
  printf 'ok    a release PR skips every group\n'
else
  printf 'FAIL  a release PR wrote [%s]\n' "$(cat "$out")"
  failures=$((failures + 1))
fi

if ((failures > 0)); then
  printf '%d case(s) failed\n' "$failures"
  exit 1
fi
