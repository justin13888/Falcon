---
title: "Install with Helm"
status: draft
---

The chart is published with each release at
`oci://ghcr.io/justin13888/charts/falcon`. Its version is also its default
image tag.

## Single node

One replica on SQLite, with the database and footage on a PersistentVolumeClaim.

```bash
kubectl create secret generic falcon-master-key \
  --from-literal=master-key="$(docker run --rm ghcr.io/justin13888/falcon generate-key)"

helm install falcon oci://ghcr.io/justin13888/charts/falcon \
  --set masterKey.existingSecret=falcon-master-key \
  --set publicOrigin=https://falcon.example.com \
  --set ingress.enabled=true
```

**Keep a copy of the master key outside the cluster.** Footage cannot be read
without it, and the chart never makes one for you.

Set `ingress.hosts` to your own host, and size `persistence.size` (50 GiB by
default) with [the sizing formula](../operations/sizing.md).

Keep the database off the disk that footage fills, on an SSD if you have one:

```yaml
persistence:
  size: 2Ti
  database: { enabled: true, storageClass: my-ssd }
  spool: { enabled: true, storageClass: my-ssd }
```

Choose this at installation. To change a server that has run, scale it to 0,
copy `falcon.sqlite*` from the data volume to the root of the database volume,
and `spool/` to `chunks/` on the spool volume, then upgrade. It would
otherwise open an empty database.

Create the first admin, then [add a camera](first-camera.md):

```bash
read -rs PASSWORD   # at least 8 characters; nothing is shown
printf '%s\n' "$PASSWORD" | kubectl exec -i deploy/falcon -- falcon admin create alice
```

## Keep cameras apart

Treat a camera as a device somebody else may control. Put the cameras on a
network of their own with no route to the internet or to the rest of your
network, and let only the cluster's nodes connect to it. Give them the time
from an NTP server on that network.

`networkPolicy` limits the other side, what Falcon can reach if a camera takes
it over:

```yaml
networkPolicy:
  enabled: true
  egress:
    - to: [{ ipBlock: { cidr: 192.0.2.0/24 } }]   # the cameras
    - to:   # push services, OIDC and S3 on the internet
        - ipBlock:
            cidr: 0.0.0.0/0
            except: [10.0.0.0/8, 100.64.0.0/10, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16]
      ports: [{ port: 443, protocol: TCP }]
```

A policy names addresses, not hosts. Add a rule for anything else Falcon uses,
such as a database in the cluster or an OIDC issuer at home. DNS and Falcon's
own pods are always allowed; if your cluster's DNS is not labelled
`k8s-app: kube-dns`, or runs on each node, add it too. The network plugin has
to enforce NetworkPolicy, or none of this has any effect.

## High availability

**Experimental**: tested in CI, but not proven over time. A stable release
covers one replica.

`values-ha.yaml` runs two replicas, which share the cameras
([how](../concepts/high-availability.md)). It needs PostgreSQL that is itself
highly available, and S3-compatible storage.

```bash
kubectl create secret generic falcon-database --from-literal=url='postgres://…'
kubectl create secret generic falcon-s3 --from-literal=secret-key='…'
helm pull oci://ghcr.io/justin13888/charts/falcon --untar
helm install falcon ./falcon -f falcon/values-ha.yaml \
  --set masterKey.existingSecret=falcon-master-key \
  --set publicOrigin=https://falcon.example.com
```

The Secrets have the names it expects. Point the `[storage.primary]` block of
its `config` value at your bucket, and put the pod network's CIDR in
`trustedProxies`. Create the first account with `falcon admin create`, or with
the setup token in any replica's log.

## Values that matter

Every value is described in the chart's `values.yaml`.

| Value | |
| --- | --- |
| `config` | Falcon's [configuration file](../reference/configuration.md), verbatim. A change restarts the pods. |
| `publicOrigin` | the address users open, such as `https://falcon.example.com` |
| `trustedProxies` | CIDRs your ingress controller connects from; without them logs name the controller as every client |
| `ingress`, `httpRoute` | one of the two; [buffering and timeouts](../operations/reverse-proxy.md) are your controller's annotations |
| `oidc.clientKey`, `oidc.clientSecret` | the Secret with the key or secret of the [OIDC client](../operations/accounts.md#oidc); the rest of `[auth]` is in `config` |
| `extraVolumes`, `extraVolumeMounts` | a volume at `/app/models` for more [models](../reference/models.md#in-a-container). **It hides the object detector in the image**: fetch that one into it too |

The chart sets `server.bind`, `server.ops_bind`, `server.public_origin`,
`server.trusted_proxies`, `cluster.replicas`, `cluster.advertise_host`,
`database.url` (from its Secret, or for a database volume),
`storage.spool_dir` (for a spool volume), `auth.client_key` or
`auth.client_secret` (from its Secret) and the master key as `FALCON_*` variables,
which override the file.

It refuses to render more than one replica on SQLite or on a `ReadWriteOnce`
volume, a missing master key, both a client key and a client secret, or both `ingress` and `httpRoute`.

Metrics and probes are on the ops port, 9464. It has no authentication, and
nothing routes it outside the cluster; an optional `ServiceMonitor` scrapes it.
