#!/usr/bin/env bash
# The commit-message rule (.convco, adr/0024) and the commands that apply it,
# asserted end to end. Run by `mise run commits:test`.
#
# - Every message under fixtures/accept/ must pass `commits:message`, read
#   from a file and from stdin; every one under fixtures/reject/ must fail
#   both ways.
# - In a throwaway repository with the commit-msg hook wired to
#   `commits:hook`: a real `git merge` commits under git's own `Merge ...`
#   message, while an ordinary commit with that subject is refused.
# - `commits:check`'s rule over a range skips a real merge commit but
#   refuses a non-merge commit whose subject starts `Merge `.
set -euo pipefail

root="$(cd -- "$(dirname -- "$0")/.." && pwd)"
fixtures="$root/commits/fixtures"
failures=0

report() { # report NAME WANT GOT
  if [[ $2 == "$3" ]]; then
    printf 'ok    %s\n' "$1"
  else
    printf 'FAIL  %s: wanted %s, got %s\n' "$1" "$2" "$3"
    failures=$((failures + 1))
  fi
}

outcome() { # outcome CMD... -> prints accept or reject
  if "$@" >/dev/null 2>&1; then echo accept; else echo reject; fi
}

from_stdin() { mise run commits:message < "$1"; }

for want in accept reject; do
  for msg in "$fixtures/$want"/*.txt; do
    name="$want/$(basename -- "$msg")"
    report "$name (file)" "$want" "$(outcome mise run commits:message "$msg")"
    report "$name (stdin)" "$want" "$(outcome from_stdin "$msg")"
  done
done

# A repository that reads no global or system git configuration, so a
# developer's hooksPath, signing or template settings cannot change the
# outcome.
repo="$(mktemp -d)"
trap 'rm -rf -- "$repo"' EXIT
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=fixture GIT_AUTHOR_EMAIL=fixture@example.invalid
export GIT_COMMITTER_NAME=fixture GIT_COMMITTER_EMAIL=fixture@example.invalid
g() { git -C "$repo" "$@"; }

g init -q -b master
cat > "$repo/.git/hooks/commit-msg" <<HOOK
#!/bin/sh
# What hk's commit-msg step runs, from this repository's git directory.
msg="\$(cd -- "\$(dirname -- "\$1")" && pwd)/\$(basename -- "\$1")"
GIT_DIR="\$(git rev-parse --absolute-git-dir)" exec mise -C "$root" run commits:hook "\$msg"
HOOK
chmod +x "$repo/.git/hooks/commit-msg"

commit() { # commit SUBJECT FILE [GIT-COMMIT-FLAG...]
  local subject=$1 file=$2
  shift 2
  echo "$file" > "$repo/$file"
  g add -- "$file"
  g commit -q "$@" -m "$subject"
}

# Setup commits bypass the hook: only the commits reported below are under
# test, and each is followed by `settle`, so one refusal cannot change what
# the next case sees.
commit 'feat: base' base --no-verify
base="$(g rev-parse HEAD)"
g switch -q -c side
commit 'fix: side' side --no-verify
g switch -q master
settle() {
  if g rev-parse -q --verify MERGE_HEAD >/dev/null; then g merge --abort; fi
  g reset -q --hard
}

report "hook: conventional commit" accept "$(outcome commit 'docs: main' main)"
settle
report "hook: real merge under git's own message" accept \
  "$(outcome g merge --no-ff --no-edit side)"
settle
report "hook: ordinary commit with a Merge subject" reject \
  "$(outcome commit "Merge branch 'side'" fake)"
settle

# The range rule, on history built without the hook.
range() { convco check -C "$repo" -c "$root/.convco" "$1"; }
g switch -q -c ranged "$base"
commit 'docs: ranged' ranged --no-verify
g merge -q --no-ff --no-verify -m "Merge branch 'side'" side
report "range: a real merge commit is skipped" accept "$(outcome range HEAD~1..HEAD)"
commit "Merge branch 'side'" fake --no-verify
report "range: a non-merge commit with a Merge subject" reject \
  "$(outcome range HEAD~1..HEAD)"

if ((failures > 0)); then
  printf '%d commit-message fixture(s) failed\n' "$failures"
  exit 1
fi
