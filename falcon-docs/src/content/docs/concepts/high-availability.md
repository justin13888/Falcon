---
title: "High availability"
status: draft
---

**Experimental.** Running several servers is built and tested in CI, but not
proven over time. A stable release covers one server.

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
  view, snapshots, measurements, the newest footage) is passed on to it.
- **An export runs on the server it was asked of.** Any server lists, reports
  and deletes it, and passes its download on.
- One server runs retention for all.

## When a server is lost

- Another takes over its cameras within `cluster.lease_ttl` (15 s) and the time
  the camera takes to connect. They are not recorded meanwhile.
- The chunk it was writing, up to 60 s, comes back if its container restarts
  with the same disk, and is lost with the pod.
- Its export jobs fail once its lease ends, finished ones too, and say so. Ask
  for them again.
- A server that is stopped properly stores its chunks and hands its cameras over
  at once.

**When PostgreSQL is out of reach for longer than a lease, no server records.**
It must be highly available itself. Exports cannot be made, listed or downloaded
meanwhile, and a server cut off that long loses its own, finished ones too.

## Set up

- Give every server the same configuration and master key.
- Set `cluster.advertise_host` to where the others reach it (the chart does).
- Servers pass requests on over plain HTTP, credentials included. Keep the
  network between them trusted, and list it in `server.trusted_proxies`.
- Alert on `falcon_cluster_cameras_unowned` staying above 0.

## First run

Each server logs a setup token of its own, and any server takes any of them.
The first one used creates the admin and voids the rest.

## Limits

- An export that reaches footage still being written on another server fails.
  Try again a minute later.
- Each server runs one export at a time and queues four more; a load balancer
  may send a request to a full one while another is idle.
- A camera whose recorder does not answer within 3 s has no measurements in the
  health API. Old values are never shown instead.
