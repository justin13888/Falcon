#!/usr/bin/env bash
# The order `mise run check` gives the tasks that touch falcon-server/ui.
# `ui:build` empties and rewrites ui/dist, which falcon-server embeds at
# compile time, and `ui:install` recreates ui/node_modules, so every task
# under `check` that compiles the workspace has to wait for both. Read from
# the task graph, so a cargo task added to `check` later is held to it too;
# cargo called from inside a script file is not seen. Run by
# `mise run ci:test`.
set -euo pipefail

cd -- "$(dirname -- "$0")/../.."
failures=0

check() { # check NAME WANT GOT
  if [[ $3 == "$2" ]]; then
    printf 'ok    %s\n' "$1"
  else
    printf 'FAIL  %s: wanted [%s], got [%s]\n' "$1" "$2" "$3"
    failures=$((failures + 1))
  fi
}

tasks="$(mise tasks ls --json)"

# graph FILTER: runs FILTER with two functions defined: `task(NAME)`, and
# `reached`, the names `check` reaches through `depends`.
graph() {
  jq -r '
    (map({key: .name, value: .}) | from_entries) as $tasks
    | def task(name): $tasks[name];
    def names: .[]? | if type == "string" then . else .task end;
    def reach: . as $seen
      | ($seen + [$seen[] | task(.).depends | names] | unique)
      | if . == $seen then . else reach end;
    def reached: ["check"] | reach;
    '"$1" <<<"$tasks"
}

for writer in ui:install ui:build; do
  check "check runs $writer" "true" "$(graph "reached | index(\"$writer\") != null")"
done

# `cargo fmt` is the one cargo command that compiles nothing.
compiling="$(graph 'reached[]
  | select(any(task(.).run[]; tostring | test("\\bcargo\\s+(?!fmt\\b)")))')"
check "test is among the compiling tasks" "test" "$(grep -x test <<<"$compiling" || true)"

for name in $compiling; do
  for writer in ui:install ui:build; do
    check "$name waits for $writer" "true" \
      "$(graph "task(\"$name\").wait_for | any(names; . == \"$writer\")")"
    # `depends` would order them too, but make `mise run $name` need npm.
    check "$name alone does not run $writer" "false" \
      "$(graph "task(\"$name\").depends | any(names; . == \"$writer\")")"
  done
done

if ((failures > 0)); then
  printf '%d case(s) failed\n' "$failures"
  exit 1
fi
