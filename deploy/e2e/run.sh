#!/usr/bin/env bash
# The web app against the compose stack, run by `mise run e2e:compose`: the
# journey in falcon-server/ui/e2e/stack, in a real browser, over the image,
# Caddy and a camera that films somebody walking by. Needs docker with
# compose, or podman with podman-compose, and an installed
# falcon-server/ui (`mise run ui:install`).
#
# FALCON_E2E_IMAGE names an image already built; otherwise deploy/Dockerfile
# is built as falcon:e2e. FALCON_E2E_COMPOSE names the compose command and
# FALCON_E2E_ENGINE the container command, found by themselves otherwise.
# The stack and its volumes are removed on exit unless FALCON_E2E_KEEP is
# set.
set -euo pipefail

here="$(cd -- "$(dirname -- "$0")" && pwd)"
root="$(cd -- "$here/../.." && pwd)"

die() {
  echo "FAIL: $*" >&2
  exit 1
}

if [[ -z ${FALCON_E2E_ENGINE:-} ]]; then
  if docker compose version >/dev/null 2>&1; then
    FALCON_E2E_ENGINE=docker FALCON_E2E_COMPOSE="${FALCON_E2E_COMPOSE:-docker compose}"
  else
    FALCON_E2E_ENGINE=podman
  fi
fi
read -ra compose <<<"${FALCON_E2E_COMPOSE:-podman-compose}"
for tool in "$FALCON_E2E_ENGINE" "${compose[0]}" curl sha256sum; do
  command -v "$tool" >/dev/null || die "e2e:compose needs $tool on PATH"
done
[[ -d $root/falcon-server/ui/node_modules ]] || die "run \`mise run ui:install\` first"

export FALCON_IMAGE="${FALCON_E2E_IMAGE:-localhost/falcon:e2e}"
if [[ -z ${FALCON_E2E_IMAGE:-} ]]; then
  "$FALCON_E2E_ENGINE" build -f "$root/deploy/Dockerfile" -t "$FALCON_IMAGE" "$root"
fi

work="$(mktemp -d)"
stack() {
  "${compose[@]}" -p falcon-e2e -f "$root/deploy/compose.yaml" -f "$here/compose.yaml" "$@"
}
cleanup() {
  local status=$?
  if ((status != 0)) && [[ -n ${FALCON_MASTER_KEY:-} ]]; then
    echo "-- the stack's logs" >&2
    stack logs --tail 200 >&2 || true
  fi
  if [[ -z ${FALCON_E2E_KEEP:-} ]]; then
    [[ -z ${FALCON_MASTER_KEY:-} ]] || stack --profile browser down --volumes >/dev/null 2>&1 || true
    rm -rf "$work"
  fi
  exit "$status"
}
trap cleanup EXIT

# Someone the bundled detector knows: the sample photograph of its own
# publisher, pinned the way deploy/models.manifest.toml pins the model.
export FALCON_E2E_PHOTO="$work/person.jpg"
curl -fsSL --retry 3 -o "$FALCON_E2E_PHOTO" \
  https://github.com/ultralytics/assets/releases/download/v0.0.0/bus.jpg
echo "c02019c4979c191eb739ddd944445ef408dad5679acab6fd520ef9d434bfbc63  $FALCON_E2E_PHOTO" |
  sha256sum --check --quiet

FALCON_MASTER_KEY="$("$FALCON_E2E_ENGINE" run --rm "$FALCON_IMAGE" generate-key)"
export FALCON_MASTER_KEY
export FALCON_DOMAIN=localhost

stack up -d falcon caddy camera

# The operator reads the setup token in the log.
SETUP_TOKEN=""
for _ in $(seq 60); do
  SETUP_TOKEN="$(stack logs falcon 2>&1 | sed 's/\x1b\[[0-9;]*m//g' |
    sed -n 's/.*setup_token=\([^ ]*\).*/\1/p' | tail -1)"
  [[ -z $SETUP_TOKEN ]] || break
  sleep 1
done
[[ -n $SETUP_TOKEN ]] || die "Falcon logged no setup token"
export SETUP_TOKEN

stack --profile browser run --rm browser
