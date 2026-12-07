#!/usr/bin/env bash
# postgres-server.sh, the nextest setup script, against a stub container
# CLI that records its arguments instead of running anything. Run by
# `mise run ci:test`, so the Docker path (the one GitHub's runners take) has
# its command line asserted on a host with no Docker.
#
# - With `docker` on PATH it is chosen, and `docker run` gets the server's
#   whole isolation: no network, the image's postgres user, a tmpfs data
#   directory, the socket directory bind-mounted with `:z`, and the label
#   naming this host and PID namespace.
# - A relative CARGO_TARGET_DIR still hands the tests an absolute socket
#   directory, which exists and is writable by the container's user.
# - The stale-server sweep removes only finished runs of this host and PID
#   namespace: a live run here, and any run labelled with another
#   namespace's identity, keep their server and socket directory.
# - The reaper removes the server through the CLI the script resolved, by
#   absolute path, even once another `docker` is first on PATH.
set -euo pipefail

root="$(cd -- "$(dirname -- "$0")/../.." && pwd)"
script="$root/.config/nextest/postgres-server.sh"
mkdir -p "$root/target"
tmp="$(mktemp -d "$root/target/postgres-server-test.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
failures=0

report() { # report NAME WANT GOT
  if [[ $2 == "$3" ]]; then
    printf 'ok    %s\n' "$1"
  else
    printf 'FAIL  %s: wanted %s, got %s\n' "$1" "$2" "$3"
    failures=$((failures + 1))
  fi
}

has() { # has NAME FILE LINE -> reports whether FILE holds LINE exactly
  if grep -Fxq -- "$3" "$2"; then report "$1" yes yes; else report "$1" yes no; fi
}

begins() { # begins NAME FILE PREFIX -> reports whether a line of FILE starts with PREFIX
  if PREFIX="$3" awk 'index($0, ENVIRON["PREFIX"]) == 1 { found = 1 } END { exit !found }' "$2"; then
    report "$1" yes yes
  else
    report "$1" yes no
  fi
}

call() { # call ARG... -> the line the stub logs for that call
  local quoted
  quoted="$(printf '%q ' "$@")"
  printf '%s' "${quoted% }"
}

lacks() { # lacks NAME FILE TEXT -> reports whether FILE has no line with TEXT
  if grep -Fq -- "$3" "$2"; then report "$1" absent present; else report "$1" absent absent; fi
}

# The stub logs each call as one line of shell-quoted arguments. `ps` lists
# the containers in $STUB_CONTAINERS (`name label=value ...` per line) that
# match its label filter, as the real CLIs do: `label=key` matches the key,
# `label=key=value` the exact pair. Everything else succeeds silently.
mkdir -p "$tmp/bin"
cat >"$tmp/bin/docker" <<'STUB'
#!/usr/bin/env bash
quoted="$(printf '%q ' "$@")"
printf '%s\n' "${quoted% }" >>"$STUB_LOG"
if [[ $1 == ps ]]; then
  filter=""
  while [[ $# -gt 0 ]]; do
    if [[ $1 == --filter ]]; then filter="${2#label=}"; fi
    shift
  done
  while read -r name labels; do
    for l in $labels; do
      if [[ $l == "$filter" || ($filter != *=* && $l == "$filter="*) ]]; then
        echo "$name"
        break
      fi
    done
  done <"$STUB_CONTAINERS"
fi
if [[ $1 == rm && -n ${STUB_REAPED:-} ]]; then echo stub >"$STUB_REAPED"; fi
STUB
chmod +x "$tmp/bin/docker"

ns="$(uname -n)-$(readlink /proc/self/ns/pid | tr -cd '0-9')"
# Above the kernel's largest pid_max (2^22), so no process ever has it.
dead=2147483646
other="other-host-4026531836"
ws="$tmp/workspace"
sockets="$ws/rel-target/falcon-test-postgres"
mkdir -p "$sockets/$ns/$dead-old" "$sockets/$other/$dead-other" "$sockets/$ns/$$-live"

export STUB_LOG="$tmp/calls" STUB_CONTAINERS="$tmp/containers"
export NEXTEST_ENV="$tmp/nextest-env" NEXTEST_RUN_ID="run-under-test"
export CARGO_TARGET_DIR="rel-target" PATH="$tmp/bin:$PATH"
unset FALCON_TEST_CONTAINER_CLI
: >"$STUB_LOG"
: >"$NEXTEST_ENV"
cat >"$STUB_CONTAINERS" <<EOF
falcon-test-postgres-$dead-old falcon.test-postgres=$ns
falcon-test-postgres-$dead-other falcon.test-postgres=$other
falcon-test-postgres-$$-live falcon.test-postgres=$ns
EOF

# exec, so the script's parent (the run's owner) is this shell, which is
# alive throughout; its reaper fires once this test exits.
status=0
(cd "$ws" && exec bash "$script") || status=$?
report "script exits 0" 0 "$status"

dir="$(sed -n 's/^FALCON_TEST_POSTGRES_SOCKET_DIR=//p' "$NEXTEST_ENV")"
name="falcon-test-postgres-$$-run-under-test"

report "socket dir handed to tests is under the absolute target dir" yes \
  "$([[ $dir == "$sockets/"* ]] && echo yes || echo "no ($dir)")"
report "socket dir exists" yes "$([[ -d $dir ]] && echo yes || echo no)"
# The permission bits only: a setgid parent directory passes its bit on.
mode="$(stat -c %a "$dir" 2>/dev/null || echo missing)"
report "socket dir is writable by the container user" 777 "${mode: -3}"

begins "docker run command line" "$STUB_LOG" "$(call run --detach --rm \
  --name "$name" \
  --label "falcon.test-postgres=$ns" \
  --network none \
  --user postgres \
  --stop-signal SIGINT \
  --tmpfs /var/lib/postgresql:rw,mode=1777 \
  --volume "$dir:/var/run/postgresql:z" \
  --entrypoint bash \
  docker.io/library/postgres:18 -c) "
lacks "no port is published" "$STUB_LOG" "--publish"
has "readiness probed over the socket" "$STUB_LOG" \
  "$(call exec "$name" pg_isready --quiet --host=/var/run/postgresql)"

report "socket dir is filed under this namespace" "$sockets/$ns/$$-run-under-test" "$dir"
has "sweep lists only this namespace's servers" "$STUB_LOG" \
  "$(call ps -a --filter "label=falcon.test-postgres=$ns" --format '{{.Names}}')"
has "finished run here: server removed" "$STUB_LOG" "$(call rm -f "falcon-test-postgres-$dead-old")"
report "finished run here: sockets removed" no \
  "$([[ -d $sockets/$ns/$dead-old ]] && echo yes || echo no)"
lacks "other namespace: server kept" "$STUB_LOG" "rm -f falcon-test-postgres-$dead-other"
report "other namespace: sockets kept" yes \
  "$([[ -d $sockets/$other/$dead-other ]] && echo yes || echo no)"
lacks "live run here: server kept" "$STUB_LOG" "rm -f falcon-test-postgres-$$-live"
report "live run here: sockets kept" yes \
  "$([[ -d $sockets/$ns/$$-live ]] && echo yes || echo no)"

# The reaper calls the CLI the script resolved, by absolute path, never
# whatever `docker` names on PATH once the run's owner exits: by then this
# test's stub may be gone and the name resolve to a real CLI and daemon.
# A second run whose owner is a subshell held open on a fifo; once the
# script is done, a decoy `docker` is put ahead of the stub on PATH, then
# the owner is released and the reaper's `rm` waited for. Stub and decoy
# both report that call on the `reaped` fifo, so the wait ends either way.
mkdir -p "$tmp/decoy-bin" "$tmp/workspace2"
mkfifo "$tmp/done" "$tmp/release" "$tmp/reaped"
: >"$tmp/calls2"
: >"$tmp/decoy"
: >"$tmp/containers2"
(
  cd "$tmp/workspace2"
  export STUB_LOG="$tmp/calls2" STUB_CONTAINERS="$tmp/containers2"
  export STUB_REAPED="$tmp/reaped" DECOY_LOG="$tmp/decoy" NEXTEST_RUN_ID="run-2"
  export PATH="$tmp/decoy-bin:$PATH"
  s=0
  bash "$script" || s=$?
  echo "$s" >"$tmp/done"
  read -r _ <"$tmp/release" || true
) &
owner2=$!
read -r status2 <"$tmp/done"
report "second run exits 0" 0 "$status2"
cat >"$tmp/decoy-bin/docker" <<'DECOY'
#!/usr/bin/env bash
quoted="$(printf '%q ' "$@")"
printf '%s\n' "${quoted% }" >>"$DECOY_LOG"
if [[ $1 == rm ]]; then echo decoy >"$STUB_REAPED"; fi
DECOY
chmod +x "$tmp/decoy-bin/docker"
: >"$tmp/release"
wait "$owner2" || true
reaped="$(timeout 30 head -n 1 "$tmp/reaped" || echo "none within 30 s")"
name2="falcon-test-postgres-$owner2-run-2"
report "reaper removes the server through the resolved CLI" stub "$reaped"
has "reaper's removal reached the stub before teardown" "$tmp/calls2" "$(call rm -f "$name2")"
report "reaper never calls the CLI PATH names after the run" "" "$(cat "$tmp/decoy")"

if ((failures > 0)); then
  echo "$failures postgres-server.sh assertion(s) failed" >&2
  exit 1
fi
