---
title: "High availability"
status: draft
---

Several Falcon servers can share one PostgreSQL database and one object store.
[Helm](../getting-started/helm.md#high-availability) sets this up. SQLite
serves one server.

```mermaid title="Two servers sharing the cameras"
flowchart LR
  cams[Cameras]:::external --> a[Falcon A]:::server
  cams --> b[Falcon B]:::server
  a <-->|passes requests on| b
  a --> pg[(PostgreSQL)]:::store
  b --> pg
  a --> s3[(Object store)]:::store
  b --> s3
```

- **One server records each camera**, under a lease in the database. The
  servers divide the cameras evenly.
- **Any server answers any request.** What only the recording server has (live
  view, snapshots, the newest footage) is passed on to it.
- One server runs retention for all.

## When a server is lost

- Another takes over its cameras within `cluster.lease_ttl` (15 s) and the time
  the camera takes to connect. They are not recorded meanwhile.
- The chunk it was writing, up to 60 s, comes back if its container restarts
  with the same disk, and is lost with the pod.
- A server that is stopped properly stores its chunks and hands its cameras over
  at once.

**When PostgreSQL is out of reach for longer than a lease, no server records.**
It must be highly available itself.

## Set up

- Give every server the same configuration and master key.
- Set `cluster.advertise_host` to where the others reach it (the chart does).
- Servers pass requests on over plain HTTP, credentials included. Keep the
  network between them trusted, and list it in `server.trusted_proxies`.
- Alert on `falcon_cluster_cameras_unowned` staying above 0.

## Limits

Some state is one server's own
([issue 135](https://github.com/justin13888/Falcon/issues/135)):

- a camera's live measurements in the health API;
- export jobs: ask the server that took the job. A job that reaches footage
  still being written on another server fails; try again a minute later;
- the first-run setup token: use `falcon admin create` instead.
