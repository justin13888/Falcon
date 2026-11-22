#!/usr/bin/env bash
# CI slots (adr/0026): a gate whose subject has not landed is keyed on a
# mise task, and activates once mise.toml defines it.
#
#   slot.sh TASK   appends `active=true` or `active=false` to $GITHUB_OUTPUT
#                  (stdout where unset), with a notice when inactive.
#   slot.sh tools TASK
#                  prints the `tool@version` specs in the `tools` tables of
#                  TASK and every task it depends on, one per line, sorted
#                  and unique.
#
# Slot jobs run with MISE_TASK_RUN_AUTO_INSTALL=false, like every other
# mise job: left on, `mise run` installs every [tools] entry in mise.toml,
# cargo:* ones built from source. They install exactly `slot.sh tools TASK`
# instead, so the task that lands a subject names its tools in its own
# `tools` table. Asserted by slot_test.sh (`mise run ci:test`).
set -euo pipefail

defined() { mise tasks info "$1" >/dev/null 2>&1; }

tools() {
  local -A seen=()
  local queue=("$1") task info dep
  while ((${#queue[@]} > 0)); do
    task=${queue[0]}
    queue=("${queue[@]:1}")
    [[ -n ${seen[$task]:-} ]] && continue
    seen[$task]=1
    info="$(mise tasks info "$task" --json)"
    jq -r '.tools // {} | to_entries[] | "\(.key)@\(.value)"' <<<"$info"
    while IFS= read -r dep; do
      [[ -n $dep ]] && queue+=("$dep")
    done < <(jq -r '.depends // [] | .[] | if type == "string" then . else .task end' <<<"$info")
  done | sort -u
}

case "${1:-}" in
  tools)
    [[ $# -eq 2 ]] || { echo "usage: slot.sh tools TASK" >&2; exit 2; }
    tools "$2"
    ;;
  "" | -*)
    echo "usage: slot.sh TASK | slot.sh tools TASK" >&2
    exit 2
    ;;
  *)
    [[ $# -eq 1 ]] || { echo "usage: slot.sh TASK" >&2; exit 2; }
    out=${GITHUB_OUTPUT:-/dev/stdout}
    if defined "$1"; then
      echo "active=true" >>"$out"
    else
      echo "::notice::slot $1 is inactive: mise.toml does not define it yet"
      echo "active=false" >>"$out"
    fi
    ;;
esac
