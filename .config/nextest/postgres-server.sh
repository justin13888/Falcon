#!/usr/bin/env bash
# Nextest setup script: one PostgreSQL server per nextest run for the
# falcon-db contract suite (falcon-db/src/testing.rs). Each test creates a
# database of its own on it, so tests stay isolated while the run starts one
# container instead of one per test.
#
# The server has no network at all (`--network none`, `listen_addresses`
# empty): it is reached only through its unix socket, in a per-run directory
# under the target dir that is bind-mounted at /var/run/postgresql. No host
# port is chosen or bound, so nothing on the host can race a run for one,
# and concurrent runs share nothing but the image.
#
# The server lives as long as the nextest process that ran this script: a
# detached reaper removes it when that process exits, and every run first
# removes the servers and socket directories of runs, on this host and in
# this PID namespace, whose nextest process is gone (a reaper that was itself
# killed).
#
# Docker is used when its CLI is present, rootless Podman otherwise;
# FALCON_TEST_CONTAINER_CLI overrides the choice.
set -euo pipefail

readonly image="docker.io/library/postgres:18"
readonly label="falcon.test-postgres"
readonly prefix="falcon-test-postgres"

# The process that ran this script is nextest itself, which outlives every
# test of the run.
owner="$PPID"

# Resolved to an absolute path once, here: the detached reaper calls it
# after the run, when PATH may name another CLI (a test's stub gone, a real
# daemon's CLI behind it) that must never receive this run's removal.
if [[ -n "${FALCON_TEST_CONTAINER_CLI:-}" ]]; then
  if ! cli="$(type -P -- "$FALCON_TEST_CONTAINER_CLI")"; then
    echo "postgres-server.sh: FALCON_TEST_CONTAINER_CLI=$FALCON_TEST_CONTAINER_CLI is not an executable" >&2
    exit 1
  fi
elif ! cli="$(type -P docker)" && ! cli="$(type -P podman)"; then
  echo "postgres-server.sh: the falcon-db PostgreSQL tests need docker or podman on PATH" >&2
  exit 1
fi
cli="$(realpath -s -- "$cli")"

run_id="${NEXTEST_RUN_ID:-$(cat /proc/sys/kernel/random/uuid)}"
name="$prefix-$owner-$run_id"
# Absolute: nextest runs this script from the workspace root but each test
# from its package's directory, so a relative CARGO_TARGET_DIR would name a
# different directory for the tests than the one created here.
# Where a pid means anything: this host and PID namespace. The container
# daemon and the target dir can be shared with runs in other namespaces (a
# devcontainer on the host's Docker socket, containerised CI runners), whose
# pids /proc here cannot see; their servers and sockets carry another
# identity and are never swept from here.
pid_ns="$(readlink /proc/self/ns/pid)"
pid_ns="${pid_ns//[^0-9]/}"
ns="$(uname -n)-$pid_ns"
sockets_root="$(realpath -m -- "${CARGO_TARGET_DIR:-$PWD/target}")/$prefix/$ns"
dir="$sockets_root/$owner-$run_id"

# A server is named `$prefix-<owner pid>-<run id>` and labelled with its
# run's namespace identity, and its socket directory is
# `<identity>/<owner pid>-<run id>`; a run of this namespace is over when no
# process here has that pid. Both sweeps only ever remove what a finished run
# of this namespace left behind, so a concurrent run's server and sockets are
# never touched.
finished() {
  local pid="${1%%-*}"
  [[ ! -d "/proc/$pid" ]]
}
while read -r stale; do
  if [[ -n "$stale" ]] && finished "${stale#"$prefix"-}"; then
    "$cli" rm -f "$stale" >/dev/null 2>&1 || true
  fi
done < <("$cli" ps -a --filter "label=$label=$ns" --format '{{.Names}}')
for stale in "$sockets_root"/*/; do
  if [[ -d "$stale" ]] && finished "$(basename "$stale")"; then
    rm -rf "$stale"
  fi
done

mkdir -p "$dir"
# The server runs as the image's `postgres` user, which is not the host
# user under either runtime; it only needs to create its socket and lock
# file here.
chmod 0777 "$dir"

# initdb and postgres directly rather than the image's entrypoint: the
# entrypoint's temporary bootstrap server would open the same socket and
# report ready before the real server starts. en_US.UTF-8 is not "C", so the
# suite still proves the COLLATE "C" columns order as SQLite does. The data
# directory is a tmpfs: nothing a test writes outlives the run.
"$cli" run --detach --rm \
  --name "$name" \
  --label "$label=$ns" \
  --network none \
  --user postgres \
  --stop-signal SIGINT \
  --tmpfs /var/lib/postgresql:rw,mode=1777 \
  --volume "$dir:/var/run/postgresql:z" \
  --entrypoint bash \
  "$image" \
  -c 'initdb --pgdata=/var/lib/postgresql/data --username=postgres --auth=trust \
        --encoding=UTF8 --locale=en_US.UTF-8 --no-sync --no-instructions >/dev/null \
      && exec postgres -D /var/lib/postgresql/data \
        -c listen_addresses= \
        -c unix_socket_directories=/var/run/postgresql \
        -c max_connections=200 \
        -c fsync=off -c synchronous_commit=off -c full_page_writes=off' \
  >/dev/null

# Detached from nextest's session and output so nextest neither waits on it
# nor reports it as a leak.
# shellcheck disable=SC2016 # expanded by the inner shell, from its arguments
setsid bash -c '
  tail --pid="$1" -f /dev/null
  "$2" rm -f "$3" >/dev/null 2>&1
  rm -rf "$4"
' reaper "$owner" "$cli" "$name" "$dir" </dev/null >/dev/null 2>&1 &

# Bounded readiness wait: initdb plus first start, 60 s at most.
for _ in $(seq 1 120); do
  if "$cli" exec "$name" pg_isready --quiet --host=/var/run/postgresql; then
    echo "FALCON_TEST_POSTGRES_SOCKET_DIR=$dir" >>"$NEXTEST_ENV"
    exit 0
  fi
  sleep 0.5
done

echo "postgres-server.sh: PostgreSQL in $name did not become ready" >&2
"$cli" logs "$name" >&2 || true
"$cli" rm -f "$name" >/dev/null 2>&1 || true
exit 1
