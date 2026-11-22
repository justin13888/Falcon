#!/usr/bin/env bash
# The CI slot helper (slot.sh), asserted against the tasks in
# fixtures/slot/mise.toml. Run by `mise run ci:test`.
set -euo pipefail

here="$(cd -- "$(dirname -- "$0")" && pwd)"
fixture="$here/fixtures/slot"
export MISE_TRUSTED_CONFIG_PATHS="$fixture${MISE_TRUSTED_CONFIG_PATHS:+:$MISE_TRUSTED_CONFIG_PATHS}"
failures=0

check() { # check NAME WANT GOT
  if [[ $3 == "$2" ]]; then
    printf 'ok    %s\n' "$1"
  else
    printf 'FAIL  %s: wanted [%s], got [%s]\n' "$1" "$2" "$3"
    failures=$((failures + 1))
  fi
}

slot() { (cd "$fixture" && bash "$here/slot.sh" "$@"); }

out="$(mktemp)"
trap 'rm -f "$out"' EXIT

: >"$out"
notice="$(GITHUB_OUTPUT="$out" slot slot-fixture:gate)"
check "defined task is active" "active=true" "$(cat "$out")"
check "active slot prints no notice" "" "$notice"

: >"$out"
notice="$(GITHUB_OUTPUT="$out" slot slot-fixture:absent)"
check "undefined task is inactive" "active=false" "$(cat "$out")"
check "inactive slot prints a notice" \
  "::notice::slot slot-fixture:absent is inactive: mise.toml does not define it yet" "$notice"

check "stdout without GITHUB_OUTPUT" "active=true" "$(unset GITHUB_OUTPUT; slot slot-fixture:bare)"

check "tools of the task and its dependencies, once each" \
  "aqua:kubernetes/kubectl@1.37.2 helm@4.3.2 kind@0.31.0" \
  "$(slot tools slot-fixture:gate | tr '\n' ' ' | sed 's/ $//')"
check "a task with no tools installs nothing" "" "$(slot tools slot-fixture:bare)"

if slot >/dev/null 2>&1; then
  check "no task is a usage error" "exit 2" "exit 0"
else
  check "no task is a usage error" "exit 2" "exit $?"
fi

if ((failures > 0)); then
  printf '%d case(s) failed\n' "$failures"
  exit 1
fi
