#!/usr/bin/env bash
# Render tests for the Falcon chart: what each value set renders, and the
# values the chart refuses. Hermetic: `helm template` only, no cluster.
# Run by `mise run helm:lint`.
set -euo pipefail

chart="$(cd -- "$(dirname -- "$0")/.." && pwd)"
failures=0

ok() { printf 'ok    %s\n' "$1"; }
fail() {
  printf 'FAIL  %s\n' "$1"
  failures=$((failures + 1))
}

# render ARGS... -> the rendered manifests on stdout; a render error fails.
render() { helm template t "$chart" "$@"; }

# expect NAME FIXED-STRING MANIFESTS: the manifests contain the line.
expect() {
  if grep -qF -- "$2" <<<"$3"; then ok "$1"; else fail "$1: no [$2]"; fi
}
# refuse NAME FIXED-STRING MANIFESTS: the manifests do not contain it.
refuse() {
  if grep -qF -- "$2" <<<"$3"; then fail "$1: found [$2]"; else ok "$1"; fi
}
# rejects NAME WANT-IN-ERROR ARGS...: rendering fails, naming WANT.
rejects() {
  local name=$1 want=$2 err
  shift 2
  if err="$(render "$@" 2>&1 >/dev/null)"; then
    fail "$name: rendered"
  elif grep -qF -- "$want" <<<"$err"; then
    ok "$name"
  else
    fail "$name: error lacks [$want]: $err"
  fi
}

key=(--set masterKey.existingSecret=falcon-key)
ha=(-f "$chart/values-ha.yaml" "${key[@]}")

# --- single-node defaults ---------------------------------------------------
single="$(render "${key[@]}")"
expect "single: one replica" "replicas: 1" "$single"
expect "single: Recreate, the volume is ReadWriteOnce" "type: Recreate" "$single"
expect "single: a data claim" "kind: PersistentVolumeClaim" "$single"
expect "single: the claim outlives the release" "helm.sh/resource-policy: keep" "$single"
expect "single: /app/data on the claim" "claimName: t-falcon-data" "$single"
expect "single: SQLite from the config" 'url = "sqlite:///app/data/falcon.sqlite?mode=rwc"' "$single"
expect "single: image tag defaults to appVersion" 'image: "ghcr.io/justin13888/falcon:0.1.0"' "$single"
expect "single: master key from the Secret" "name: falcon-key" "$single"
refuse "single: no chart-made key Secret with an existing one" "kind: Secret" "$single"
refuse "single: no database URL override" "FALCON_DATABASE__URL" "$single"
refuse "single: no spool override" "FALCON_STORAGE__SPOOL_DIR" "$single"
if [[ $(grep -cF "kind: PersistentVolumeClaim" <<<"$single") == 1 ]]; then
  ok "single: one claim for everything"
else
  fail "single: one claim for everything"
fi
expect "single: the scheduler is told what it needs" "memory: 1Gi" "$single"
# Kubernetes would set FALCON_PORT and others for a Service named `falcon`, and
# Falcon refuses a FALCON_ variable it does not know.
expect "single: no variables for the namespace's Services" "enableServiceLinks: false" "$single"
refuse "single: no PDB" "kind: PodDisruptionBudget" "$single"
refuse "single: no NetworkPolicy" "kind: NetworkPolicy" "$single"
refuse "single: no ServiceMonitor" "kind: ServiceMonitor" "$single"
refuse "single: no Ingress" "kind: Ingress" "$single"
expect "listeners: main bind" 'value: "0.0.0.0:3000"' "$single"
expect "listeners: ops bind" 'value: "0.0.0.0:9464"' "$single"
expect "listeners: no trusted proxies by default" "value: \"[]\"" "$single"

probes="$(render "${key[@]}" --show-only templates/deployment.yaml)"
for probe in startupz readyz livez; do
  if grep -A2 -F -- "path: /$probe" <<<"$probes" | grep -qF "port: ops"; then
    ok "probe /$probe on the ops port"
  else
    fail "probe /$probe on the ops port"
  fi
done
expect "probes: a slow start is not killed" "failureThreshold: 120" "$probes"
expect "pod: read-only root filesystem" "readOnlyRootFilesystem: true" "$probes"
expect "pod: non-root" "runAsNonRoot: true" "$probes"

# --- separate volumes ---------------------------------------------------------
apart="$(render "${key[@]}" --set persistence.database.enabled=true \
  --set persistence.database.storageClass=ssd --set persistence.spool.enabled=true \
  --set persistence.spool.existingClaim=my-spool)"
expect "apart: footage stays where it was" "claimName: t-falcon-data" "$apart"
expect "apart: a claim for the database" "claimName: t-falcon-database" "$apart"
expect "apart: on its own storage class" 'storageClassName: "ssd"' "$apart"
expect "apart: the database is opened there" \
  'value: "sqlite:///app/database/falcon.sqlite?mode=rwc"' "$apart"
expect "apart: the volume is mounted there" "mountPath: /app/database" "$apart"
expect "apart: an existing claim for the spool" "claimName: my-spool" "$apart"
expect "apart: chunks are spooled there" "value: /app/spool/chunks" "$apart"
expect "apart: the spool is mounted there" "mountPath: /app/spool" "$apart"
refuse "apart: no claim beside an existing one" "name: t-falcon-spool" "$apart"
if [[ $(grep -cF "helm.sh/resource-policy: keep" <<<"$apart") == 2 ]]; then
  ok "apart: both made claims outlive the release"
else
  fail "apart: both made claims outlive the release"
fi

# --- OIDC client ---------------------------------------------------------------
refuse "oidc: no client credential by default" "OIDC_CLIENT" "$single"
oidckey="$(render "${key[@]}" --set oidc.clientKey.existingSecret=my-oidc)"
expect "oidc: the key from its Secret" "name: my-oidc" "$oidckey"
expect "oidc: Falcon reads the key there" "name: FALCON_AUTH__CLIENT_KEY__VAR" "$oidckey"
refuse "oidc: no secret beside a key" "CLIENT_SECRET" "$oidckey"
oidcsecret="$(render "${key[@]}" --set oidc.clientSecret.existingSecret=my-oidc)"
expect "oidc: Falcon reads the secret there" "name: FALCON_AUTH__CLIENT_SECRET__VAR" "$oidcsecret"
refuse "oidc: no key beside a secret" "CLIENT_KEY" "$oidcsecret"
rejects "oidc: a key and a secret" "are alternatives" "${key[@]}" \
  --set oidc.clientKey.existingSecret=a --set oidc.clientSecret.existingSecret=b

# --- HA -----------------------------------------------------------------------
haout="$(render "${ha[@]}")"
expect "ha: two replicas" "replicas: 2" "$haout"
expect "ha: RollingUpdate keeps a replica serving" "maxUnavailable: 0" "$haout"
refuse "ha: no claim" "kind: PersistentVolumeClaim" "$haout"
expect "ha: /app/data is scratch" "emptyDir: {}" "$haout"
expect "ha: PostgreSQL URL from its Secret" "name: falcon-database" "$haout"
expect "ha: database URL overrides the config" "name: FALCON_DATABASE__URL" "$haout"
expect "ha: S3 secret from its Secret" "name: falcon-s3" "$haout"
expect "ha: S3 storage" 'kind = "s3"' "$haout"
expect "ha: PDB" "kind: PodDisruptionBudget" "$haout"
expect "ha: NetworkPolicy" "kind: NetworkPolicy" "$haout"
expect "ha: replicas spread across nodes" "topologyKey: kubernetes.io/hostname" "$haout"
expect "ha: spread selector rendered" "app.kubernetes.io/instance: 't'" "$haout"

expect "ha: every replica says how many there are" "name: FALCON_CLUSTER__REPLICAS" "$haout"
if grep -A3 -F "name: FALCON_CLUSTER__ADVERTISE_HOST" <<<"$haout" | grep -qF "fieldPath: status.podIP"; then
  ok "ha: replicas reach each other by pod address"
else
  fail "ha: replicas reach each other by pod address"
fi

np="$(render "${ha[@]}" --show-only templates/networkpolicy.yaml)"
expect "networkpolicy: ingress only, egress open" "policyTypes: [Ingress]" "$np"
refuse "networkpolicy: no egress rules by default" "egress:" "$np"
expect "networkpolicy: ops port from the namespace by default" "- podSelector: {}" "$np"

npfrom="$(render "${ha[@]}" --set 'networkPolicy.apiFrom[0].ipBlock.cidr=10.0.0.0/8' \
  --show-only templates/networkpolicy.yaml)"
expect "networkpolicy: apiFrom names the ingress" "cidr: 10.0.0.0/8" "$npfrom"
if [[ $(grep -cF "app.kubernetes.io/instance: t" <<<"$npfrom") == 3 ]]; then
  ok "networkpolicy: replicas reach each other beside apiFrom"
else
  fail "networkpolicy: replicas reach each other beside apiFrom"
fi

npout="$(render "${ha[@]}" --set 'networkPolicy.egress[0].to[0].ipBlock.cidr=192.0.2.0/24' \
  --show-only templates/networkpolicy.yaml)"
expect "networkpolicy: egress is limited once named" "policyTypes: [Ingress, Egress]" "$npout"
expect "networkpolicy: egress to what is named" "cidr: 192.0.2.0/24" "$npout"
expect "networkpolicy: egress to the cluster's DNS" "k8s-app: kube-dns" "$npout"
if sed -n '/^  egress:/,/^  ingress:/p' <<<"$npout" | grep -qF "app.kubernetes.io/instance: t"; then
  ok "networkpolicy: replicas reach each other beside egress"
else
  fail "networkpolicy: replicas reach each other beside egress"
fi

# --- optional resources ----------------------------------------------------------
sm="$(render "${key[@]}" --set serviceMonitor.enabled=true --show-only templates/servicemonitor.yaml)"
expect "servicemonitor: scrapes the ops port" "- port: ops" "$sm"
expect "servicemonitor: /metrics" "path: /metrics" "$sm"

ing="$(render "${key[@]}" --set ingress.enabled=true --show-only templates/ingress.yaml)"
expect "ingress: routes the main port" "name: http" "$ing"
refuse "ingress: never the ops port" "name: ops" "$ing"

route="$(render "${key[@]}" --set httpRoute.enabled=true \
  --set 'httpRoute.parentRefs[0].name=gw' --set httpRoute.timeouts.request=0s \
  --show-only templates/httproute.yaml)"
expect "httproute: the main port" "port: 3000" "$route"
expect "httproute: timeouts pass through" "request: 0s" "$route"

secret="$(render --set masterKey.value=c2VjcmV0 --show-only templates/secret.yaml)"
expect "secret: kept on uninstall" "helm.sh/resource-policy: keep" "$secret"
expect "secret: holds the key" "master-key: \"YzJWamNtVjA=\"" "$secret"

nokey="$(render --set masterKey.enabled=false --show-only templates/deployment.yaml)"
refuse "masterKey.enabled=false: no key variable" "FALCON_MASTER_KEY" "$nokey"

proxies="$(render "${key[@]}" --set 'trustedProxies[0]=10.244.0.0/16' --show-only templates/deployment.yaml)"
expect "trustedProxies: a JSON list figment parses" 'value: "[\"10.244.0.0/16\"]"' "$proxies"

# Falcon reads every FALCON_* variable as a config key (split on `__`) and
# refuses unknown keys, ignoring only FALCON_CONFIG and FALCON_MASTER_KEY
# (falcon-core config.rs). Any other FALCON_ name must be a nested key, or
# the server refuses to start.
everything="$(render "${ha[@]}" --set 'extraEnv[0].name=PLAIN' --set 'extraEnv[0].value=x' \
  --show-only templates/deployment.yaml)"
while read -r var; do
  case "$var" in
    FALCON_CONFIG | FALCON_MASTER_KEY | FALCON_*__*) ok "env $var is a config key or ignored" ;;
    *) fail "env $var: Falcon would read it as an unknown config key" ;;
  esac
done < <(grep -oE 'name: FALCON_[A-Z0-9_]+' <<<"$everything" | sed 's/^name: //')

# --- refusals ----------------------------------------------------------------
rejects "SQLite refuses a second replica" "adr/0075" "${key[@]}" --set replicaCount=2
rejects "a ReadWriteOnce volume refuses a second replica" "ReadWriteOnce" \
  "${key[@]}" --set replicaCount=2 --set database.existingSecret=db
rejects "a database volume is for SQLite" "set one" \
  "${key[@]}" --set persistence.database.enabled=true --set database.existingSecret=db
rejects "a spool volume serves one replica" "one replica" \
  "${ha[@]}" --set persistence.spool.enabled=true
rejects "a master key is required" "masterKey" --set replicaCount=1
rejects "ingress and httpRoute are exclusive" "alternatives" \
  "${key[@]}" --set ingress.enabled=true --set httpRoute.enabled=true --set 'httpRoute.parentRefs[0].name=gw'
rejects "the ops port differs from the main port" "opsPort" "${key[@]}" --set service.opsPort=3000
rejects "an HTTPRoute needs a Gateway" "parentRefs" "${key[@]}" --set httpRoute.enabled=true

if ((failures > 0)); then
  printf '%d case(s) failed\n' "$failures"
  exit 1
fi
