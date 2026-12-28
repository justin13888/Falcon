#!/usr/bin/env bash
# The Falcon chart on a kind cluster (adr/0041), run by `mise run e2e:kind`
# on the master CI tier. Needs docker, kind, helm, kubectl and openssl.
#
#   single node  values.yaml + e2e/single.yaml: Recreate on a bound PVC; the
#                probes answer on the ops port and /metrics nowhere else; a
#                synthetic camera records; after the pod is deleted the
#                replacement comes back ready, still recording, with the
#                database it left on the volume.
#   HA           values-ha.yaml + e2e/ha.yaml on PostgreSQL and an S3 store
#                (e2e/backing.yaml): both replicas ready with the database
#                and storage checks ok; a PDB allowing one disruption; the
#                Service keeps answering while a replica is deleted, and the
#                Deployment returns to two ready replicas. Two cameras are
#                recorded by one replica each; when a pod is killed the other
#                records both within the lease (adr/0075).
#
# FALCON_E2E_IMAGE names an image already built (CI builds it with the
# layer cache); otherwise deploy/Dockerfile is built as falcon:e2e.
# FALCON_E2E_CLUSTER names the cluster (default falcon-e2e); one this script
# creates it deletes on exit unless FALCON_E2E_KEEP is set.
set -euo pipefail

here="$(cd -- "$(dirname -- "$0")" && pwd)"
chart="$(cd -- "$here/.." && pwd)"
root="$(cd -- "$chart/../../.." && pwd)"
cluster="${FALCON_E2E_CLUSTER:-falcon-e2e}"
ctx="kind-$cluster"
image="${FALCON_E2E_IMAGE:-}"
curl_image="curlimages/curl:8.19.0"

for tool in docker kind helm kubectl openssl; do
  command -v "$tool" >/dev/null || { echo "e2e:kind needs $tool on PATH" >&2; exit 1; }
done

k() { kubectl --context "$ctx" "$@"; }
step() { printf '\n== %s\n' "$*"; }
die() {
  echo "FAIL: $*" >&2
  exit 1
}

created=false
cleanup() {
  local status=$?
  if ((status != 0)); then
    echo "-- diagnostics" >&2
    k get all,pvc,pdb,networkpolicy -A -o wide >&2 || true
    for ns in falcon-single falcon-ha; do
      k -n "$ns" describe pods >&2 || true
      k -n "$ns" logs -l app.kubernetes.io/name=falcon --all-containers --tail=200 --prefix >&2 || true
    done
  fi
  if $created && [[ -z ${FALCON_E2E_KEEP:-} ]]; then
    kind delete cluster --name "$cluster" || true
  fi
  exit "$status"
}
trap cleanup EXIT

if [[ -z $image ]]; then
  step "build the image"
  image=falcon:e2e
  docker build -f "$root/deploy/Dockerfile" --target runtime \
    --build-arg "FALCON_GIT_SHA=$(git -C "$root" rev-parse HEAD)" -t "$image" "$root"
fi

step "cluster $cluster"
if ! kind get clusters | grep -qx "$cluster"; then
  kind create cluster --name "$cluster" --wait 180s
  created=true
fi
kind load docker-image "$image" --name "$cluster"

image_args=(
  --set "image.repository=${image%:*}"
  --set "image.tag=${image##*:}"
  --set image.pullPolicy=Never
  --wait --timeout 8m
)

# A curl pod in NS, for requests from inside the cluster (and, with the
# NetworkPolicy on, from inside the release's namespace).
curl_pod() {
  k -n "$1" run curl --image="$curl_image" --restart=Never --command -- sleep 3600
  k -n "$1" wait --for=condition=Ready pod/curl --timeout=120s
}
# get NS URL: the body, failing on a non-2xx answer.
get() { k -n "$1" exec curl -- curl -fsS --max-time 5 "$2"; }
# code NS URL: the HTTP status alone.
code() { k -n "$1" exec curl -- curl -s -o /dev/null -w '%{http_code}' --max-time 5 "$2"; }
# eventually DESCRIPTION COMMAND...: COMMAND succeeds within 90 s.
eventually() {
  local what=$1
  shift
  for _ in $(seq 45); do
    if "$@" >/dev/null 2>&1; then return 0; fi
    sleep 2
  done
  die "$what"
}
# frames NS URL: the camera's recorded-frame count from /metrics, or 0.
frames() {
  get "$1" "$2" | awk '/^falcon_recorder_frames_recorded_total/ { n += $NF } END { print n + 0 }'
}
recording() { (($(frames "$1" "$2") > 0)); }
# jsonpath_is NS RESOURCE PATH WANT: the field reads WANT, evaluated afresh
# on every call, so `eventually` can retry it.
jsonpath_is() { [[ $(k -n "$1" get "$2" -o jsonpath="{$3}") == "$4" ]]; }

# --- single node ---------------------------------------------------------------
ns=falcon-single
svc=http://falcon
step "single node: install"
# Named as the docs name it: Kubernetes then has FALCON_* variables of its own.
k create namespace "$ns"
k -n "$ns" create secret generic falcon-key --from-literal=master-key="$(openssl rand -base64 32)"
helm --kube-context "$ctx" install falcon "$chart" -n "$ns" \
  -f "$here/single.yaml" --set masterKey.existingSecret=falcon-key "${image_args[@]}"
curl_pod "$ns"

step "single node: Recreate on a bound volume"
jsonpath_is "$ns" deploy/falcon .spec.strategy.type Recreate || die "strategy is not Recreate"
jsonpath_is "$ns" pvc/falcon-data .status.phase Bound || die "the data claim is not bound"

step "single node: probes on the ops port, /metrics only there"
for probe in livez startupz readyz; do
  get "$ns" "$svc:9464/$probe" >/dev/null || die "/$probe is not 200"
done
[[ $(code "$ns" "$svc:3000/metrics") == 404 ]] || die "/metrics answers on the main port"

step "single node: a camera imported into the running pod records"
k -n "$ns" exec -i deploy/falcon -- falcon config import /dev/stdin <<'TOML'
[cameras.e2e]
id = "0192f7b8-7c80-7000-8000-0000000000e2"
name = "e2e"
url = "synthetic://e2e?fps=10&keyframe_every=10"
recording = { continuous_days = 1 }
detection_enabled = false
face_enabled = false
TOML
eventually "no frames recorded" recording "$ns" "$svc:9464/metrics"
get "$ns" "$svc:9464/readyz" | grep -q '"cameras":"ok"' || die "/readyz does not report the camera ok"

step "single node: an account, then the pod is replaced"
printf 'e2e-password-1\n' | k -n "$ns" exec -i deploy/falcon -- falcon admin create e2e --role admin
get "$ns" "$svc:3000/api/setup" | grep -q '"required":false' || die "setup still required after admin create"
old="$(k -n "$ns" get pod -l app.kubernetes.io/instance=falcon -o jsonpath='{.items[0].metadata.name}')"
k -n "$ns" delete pod "$old" --wait=true
k -n "$ns" rollout status deploy/falcon --timeout=5m
eventually "the replacement is not ready" get "$ns" "$svc:9464/readyz"
get "$ns" "$svc:3000/api/setup" | grep -q '"required":false' ||
  die "the account did not survive the pod: the database is not on the volume"
eventually "the replacement records no frames" recording "$ns" "$svc:9464/metrics"

# --- HA ------------------------------------------------------------------------------
ns=falcon-ha
svc=http://ha-falcon
step "HA: backing services"
k create namespace "$ns"
pg_password="$(openssl rand -hex 16)"
s3_secret="$(openssl rand -hex 16)"
k -n "$ns" create secret generic backing \
  --from-literal=postgres-password="$pg_password" --from-literal=s3-secret="$s3_secret"
k -n "$ns" apply -f "$here/backing.yaml"
k -n "$ns" rollout status deploy/postgres --timeout=3m
k -n "$ns" rollout status deploy/s3 --timeout=3m

step "HA: install"
k -n "$ns" create secret generic falcon-key --from-literal=master-key="$(openssl rand -base64 32)"
k -n "$ns" create secret generic falcon-database \
  --from-literal=url="postgres://falcon:$pg_password@postgres/falcon"
k -n "$ns" create secret generic falcon-s3 --from-literal=secret-key="$s3_secret"
helm --kube-context "$ctx" install ha "$chart" -n "$ns" \
  -f "$chart/values-ha.yaml" -f "$here/ha.yaml" --set masterKey.existingSecret=falcon-key "${image_args[@]}"
curl_pod "$ns"

step "HA: two ready replicas on PostgreSQL and S3"
jsonpath_is "$ns" deploy/ha-falcon .status.readyReplicas 2 || die "not two ready replicas"
ready="$(get "$ns" "$svc:9464/readyz")"
grep -q '"database":"ok"' <<<"$ready" || die "database check: $ready"
grep -q '"storage":"ok"' <<<"$ready" || die "storage check: $ready"
k -n "$ns" get networkpolicy ha-falcon >/dev/null || die "no NetworkPolicy"
eventually "the PDB does not allow one disruption" \
  jsonpath_is "$ns" pdb/ha-falcon .status.disruptionsAllowed 1

# metric POD NAME: the sum of a metric's samples on one pod.
metric() {
  local ip
  ip="$(k -n "$ns" get pod "$1" -o jsonpath='{.status.podIP}')"
  get "$ns" "http://$ip:9464/metrics" | awk -v name="$2" '$1 ~ "^" name { n += $NF } END { print n + 0 }'
}
# records POD: it has recorded a frame.
records() { (($(metric "$1" falcon_recorder_frames_recorded_total) > 0)); }
ha_pods() { k -n "$ns" get pod -l app.kubernetes.io/instance=ha -o jsonpath='{.items[*].metadata.name}'; }
# leases: how many cameras each replica holds, sorted, as PostgreSQL has it.
leases() {
  k -n "$ns" exec deploy/postgres -- psql -U falcon -d falcon -tAc \
    "SELECT COALESCE(string_agg(n::text, ' ' ORDER BY n), '') FROM (SELECT count(*) AS n FROM camera_leases
     WHERE expires_at > extract(epoch from now()) * 1000 GROUP BY holder) AS held"
}
leases_are() { [[ $(leases) == "$1" ]]; }

step "HA: each camera is recorded by one replica"
for n in 1 2; do
  cat <<TOML
[cameras.ha$n]
id = "0192f7b8-7c80-7000-8000-0000000000a$n"
name = "ha$n"
url = "synthetic://ha$n?fps=10&keyframe_every=10"
recording = { continuous_days = 1 }
detection_enabled = false
face_enabled = false
TOML
done | k -n "$ns" exec -i deploy/ha-falcon -- falcon config import /dev/stdin
eventually "the replicas do not hold one camera each" leases_are "1 1"
for pod in $(ha_pods); do
  eventually "$pod records nothing" records "$pod"
done

step "HA: a killed replica's camera is taken over within the lease"
read -r victim survivor <<<"$(ha_pods)"
k -n "$ns" delete pod "$victim" --grace-period=0 --force --wait=false
# cluster.lease_ttl is 15 s; its replacement may already share with the
# survivor by the time this looks, so what counts is that no camera waits.
sleep 17
unowned() {
  k -n "$ns" exec deploy/postgres -- psql -U falcon -d falcon -tAc \
    "SELECT count(*) FROM cameras c WHERE NOT EXISTS (SELECT 1 FROM camera_leases l
     WHERE l.camera_id = c.id AND l.expires_at > extract(epoch from now()) * 1000)"
}
[[ $(unowned) == 0 ]] || die "a camera has no owner after the lease ended"
eventually "the survivor records nothing" records "$survivor"
k -n "$ns" rollout status deploy/ha-falcon --timeout=5m
eventually "not back to one camera each" leases_are "1 1"

step "HA: the Service keeps answering while a replica goes"
victim="$(k -n "$ns" get pod -l app.kubernetes.io/instance=ha -o jsonpath='{.items[0].metadata.name}')"
k -n "$ns" delete pod "$victim" --wait=false
for _ in $(seq 20); do
  k -n "$ns" exec curl -- curl -fsS --max-time 5 --retry 2 --retry-connrefused "$svc:9464/readyz" >/dev/null ||
    die "the Service stopped answering /readyz while one replica was deleted"
  sleep 1
done
k -n "$ns" rollout status deploy/ha-falcon --timeout=5m
eventually "not back to two ready replicas" \
  jsonpath_is "$ns" deploy/ha-falcon .status.readyReplicas 2

step "kind e2e passed"
