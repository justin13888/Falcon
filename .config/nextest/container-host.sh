#!/usr/bin/env bash
# Nextest setup script for the falcon-db contract suite (falcon-db/src/testing.rs).
#
# testcontainers finds a container runtime through DOCKER_HOST or the
# default Docker socket, and knows nothing of Podman. When neither is set up
# and a rootless Podman socket exists, point DOCKER_HOST at it for the tests
# nextest runs after this script. An explicit DOCKER_HOST always wins.
set -euo pipefail

if [[ -n "${DOCKER_HOST:-}" || -S /var/run/docker.sock ]]; then
  exit 0
fi

podman_socket="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/podman/podman.sock"
if [[ -S "$podman_socket" ]]; then
  echo "DOCKER_HOST=unix://$podman_socket" >> "$NEXTEST_ENV"
fi
