---
title: "Reverse proxy"
status: draft
---

**Owns:** `deploy/nginx/*` (the shipped canonical nginx configuration) + operator guidance for fronting Falcon with a reverse proxy
**Related:** [../api/http.md](../api/http.md) (TLS assumption A1, unauthenticated surfaces A2, CORS), [../configuration.md](../configuration.md) (`server.public_origin`, `server.cors_allow_origins`, `observability.metrics_bind`), [../stream/hls.md](../stream/hls.md) (playlist/segment cache semantics), [deployment.md](deployment.md)

## Purpose

Falcon binds plain HTTP and never terminates TLS
([../api/http.md](../api/http.md) A1) — the trust chain is the reverse
proxy's job. This runbook pins the two supported proxies with literal
configurations covering the parts that are easy to get wrong: WebSocket
upgrade for GraphQL subscriptions, buffering and caching for live HLS,
rate limiting (which Falcon delegates here entirely,
[../api/http.md](../api/http.md) D6), forwarded client-IP headers, and
network policy for the unauthenticated surfaces.

## Design

### Invariants any proxy must satisfy

1. **`server.public_origin` = the proxy's external origin** (e.g.
   `https://falcon.example.com`). Falcon materializes absolute HLS URLs
   from it; a mismatch produces playlists that point at the wrong host.
2. **WebSocket upgrade on `GET /graphql`** (subprotocols
   `graphql-transport-ws` / `graphql-ws`); the proxy's idle/read timeout
   must exceed the subscription client's keepalive ping interval.
3. **Live playlists (`/streams/*/…​.m3u8`) reach the client unbuffered and
   uncached** — Falcon already sends `Cache-Control: no-cache`; the proxy
   must not buffer the response or override the header. Segments
   (`…​.m4s`) carry `max-age` and may be cached.
4. **No proxy-added CORS headers.** Falcon owns CORS via
   `server.cors_allow_origins` ([../api/http.md](../api/http.md)); a proxy
   that injects `Access-Control-Allow-Origin: *` silently widens it.
5. **Network policy for unauthenticated surfaces**: `/metrics` and
   `/streams/*` are unauthenticated by design
   ([../api/http.md](../api/http.md) A2). Expose `/streams/*` only if the
   deployment accepts network-trusted stream access; keep `/metrics` off
   the public origin — with `observability.metrics_bind` set, `/metrics`
   is not even mounted on the public bind, and the ops port is simply not
   proxied.
6. **Rate limiting and connection caps are configured here, not in
   Falcon** ([../api/http.md](../api/http.md) D6). Falcon applies none, so
   an unfronted deployment has no flood protection at all. Worked
   configurations below.
7. **`X-Forwarded-For` must be set, and `server.trusted_proxies` must
   name the proxy** ([../api/http.md](../api/http.md) A4), or client IPs
   never appear in Falcon's audit and auth-failure logs. See the
   forwarded-headers section.
8. **LL-HLS is live, so these two are requirements rather than advice**
   ([../stream/hls.md](../stream/hls.md) D1):
   - **Response buffering must be off on the playlist route.** A blocking
     reload (`playlist.m3u8?_HLS_msn=…`) is a long-held GET the server
     answers the instant a part is published. A buffering proxy holds that
     response until it decides it is complete, which hands back exactly the
     latency the blocking reload removes. The unbuffered-playlist rule
     above is what enforces this; it is no longer merely a nicety.
   - **The client-facing listener should speak HTTP/2.** A low-latency
     player keeps a blocking playlist reload parked *while* fetching parts,
     so it needs more concurrent requests per camera than HTTP/1.1's
     per-origin connection limit comfortably gives — and a wall view
     multiplies that by every tile.

   Proxy read timeouts must also exceed Falcon's own 6 s blocking-reload
   cap, or the proxy severs a request the server was about to answer. The
   shipped nginx configuration's 60 s default is far clear of it.
9. **Forward the client's `Host` unchanged, and list the public hostname
   in `server.allowed_hosts`.** Falcon refuses (`403`) a request whose
   `Host` is not an IP address, `localhost`, or an `allowed_hosts` entry —
   the DNS-rebinding defence — and one whose `Origin` is neither the
   `Host`'s own host and port, `server.public_origin`, nor in
   `server.cors_allow_origins` ([../api/http.md](../api/http.md),
   [../configuration.md](../configuration.md)). A proxy that rewrites
   `Host` to the upstream address, or drops its port as nginx `$host` does,
   breaks same-origin requests: the shipped nginx configuration forwards
   `$http_host`, and Traefik passes `Host` through by default. Behind
   `https://nvr.example.com`, set `allowed_hosts = ["nvr.example.com"]`.

### nginx

One file for `/etc/nginx/conf.d/falcon.conf` — conf.d files are included
at `http` level, so the zones, the upstream, and the `server` block that
consumes them all live in it. **The listing below is the normative copy;
`deploy/nginx/falcon.conf` ships it byte-identically** and the compose
stack's `proxy` service loads it (mounted over `/etc/nginx/conf.d/`,
published as `http://localhost:8080` —
[deployment.md](deployment.md)), so the configuration is exercised, not
just documented. A change to one is a change to both, doc first
([../README.md](../README.md)). Copying it to a same-host install takes
two substitutions, both marked in comments: the upstream `server` line
(`127.0.0.1:3000` instead of the compose service name) and the production
TLS listener.

```nginx
# Falcon reverse proxy — the shipped copy of the canonical nginx
# configuration in docs/operations/reverse-proxy.md (the doc's listing is
# normative and the two are kept identical; docs/README.md: the document
# wins). The compose stack's `proxy` service mounts this directory over
# /etc/nginx/conf.d/ and publishes the listener as http://localhost:8080.
#
# Written to be copied: for a same-host install change the one `server`
# line in the upstream block to 127.0.0.1:3000, and terminate TLS by
# swapping the listener as commented in the server block.

# --- http {} level -----------------------------------------------------
# conf.d files are included at http level, so zones and the upstream are
# valid here.

# Falcon's plain-HTTP bind (api/http.md A1). The compose stack resolves
# the service name; a same-host install uses 127.0.0.1:3000. Upstream
# keepalive absorbs HTTP/1.1's connection-per-request cost on the segment
# path (reverse-proxy.md D3); it needs `proxy_http_version 1.1` and a
# cleared `Connection` header in every location that proxies. Every
# location also forwards the client's `Host` verbatim, port included
# (`$http_host`, not `$host`): Falcon refuses a Host it does not recognize
# and an Origin whose host:port differs from the Host (api/http.md).
upstream falcon_backend {
    server falcon:3000;
    keepalive 32;
}

# Two independent request-rate buckets. They are separate on purpose: API
# calls are human-paced, segment fetches are machine-paced (see below).
limit_req_zone  $binary_remote_addr zone=falcon_api:10m  rate=10r/s;
limit_req_zone  $binary_remote_addr zone=falcon_hls:10m  rate=50r/s;
# Concurrent connections per client IP. Sized for a browser opening several
# players plus a subscription socket, not for one tab.
limit_conn_zone $binary_remote_addr zone=falcon_conn:10m;

limit_req_status  429;
limit_conn_status 429;
# Log rejections at warn so they are visible without being noise at info.
limit_req_log_level warn;

# --- server {} ---------------------------------------------------------
server {
    # The compose stack terminates plain HTTP — it is a dev stack
    # (deployment.md D2) and ships no certificate material. Production
    # terminates TLS here instead (api/http.md A1):
    #     listen 443 ssl;
    #     http2 on;
    #     ssl_certificate     /etc/nginx/tls/falcon.crt;
    #     ssl_certificate_key /etc/nginx/tls/falcon.key;
    listen 80;
    # Sole (therefore default) vhost: serves any Host. Set your hostname
    # here when this server block is not the only one.
    server_name _;

    # 64 concurrent connections per client IP across the whole vhost.
    limit_conn falcon_conn 64;

    # GraphQL POST bodies are documents, not uploads (api/http.md A3).
    client_max_body_size 1m;

    # GraphQL: POST queries/mutations and WebSocket subscriptions share the
    # route. `Upgrade`/`Connection` enable the WS handshake; the read
    # timeout only needs to outlast the graphql-transport-ws ping interval.
    location /graphql {
        # 10 r/s sustained, absorbing bursts of 20 without delaying them.
        # `nodelay` matters: a UI that fires several queries on page load
        # must not be queued behind the bucket.
        limit_req zone=falcon_api burst=20 nodelay;

        proxy_pass http://falcon_backend;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $http_host;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_read_timeout 300s;
    }

    # Live playlists: deliver immediately, never buffer or cache. Playlist
    # reloads run at roughly one per target duration per player, so they
    # ride the HLS bucket, not the API one.
    location ~ ^/streams/.+\.m3u8$ {
        limit_req zone=falcon_hls burst=100 nodelay;

        proxy_pass http://falcon_backend;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $http_host;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_buffering off;
    }

    # Segment fetches: high rate by nature — one request per segment per
    # player, multiplied by every tile in a wall view, and a seek issues a
    # burst of them. A generous bucket with a large burst. Segments carry
    # `max-age` and may be cached; nothing here overrides that.
    location ~ ^/streams/.+\.(m4s|mp4)$ {
        limit_req zone=falcon_hls burst=200 nodelay;

        proxy_pass http://falcon_backend;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $http_host;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }

    # Health probes: never rate-limited. A limiter that 429s the liveness
    # probe manufactures the outage it was installed to prevent.
    location /health/ {
        proxy_pass http://falcon_backend;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $http_host;
    }

    # Everything else (playground when enabled, ops UI). No proxy-added
    # CORS headers anywhere: Falcon owns CORS via server.cors_allow_origins.
    location / {
        limit_req zone=falcon_api burst=20 nodelay;

        proxy_pass http://falcon_backend;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $http_host;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

### Traefik

File-provider dynamic configuration (`falcon.yml`), Falcon on
`127.0.0.1:3000`; Traefik handles WebSocket upgrades transparently:

```yaml
http:
  routers:
    # Segment + playlist fetches: matched first (higher priority) so they
    # get the streaming bucket rather than the API one.
    falcon-hls:
      rule: "Host(`falcon.example.com`) && PathPrefix(`/streams/`)"
      priority: 200
      entryPoints: [websecure]
      tls: {}
      middlewares: [falcon-hls-ratelimit, falcon-inflight]
      service: falcon
    # Health probes: no rate limit, no connection cap.
    falcon-health:
      rule: "Host(`falcon.example.com`) && PathPrefix(`/health/`)"
      priority: 300
      entryPoints: [websecure]
      tls: {}
      service: falcon
    falcon-api:
      rule: "Host(`falcon.example.com`)"
      priority: 100
      entryPoints: [websecure]
      tls: {}
      middlewares: [falcon-api-ratelimit, falcon-inflight]
      service: falcon

  middlewares:
    # 10 r/s average, burst 20 — matches the nginx API bucket.
    falcon-api-ratelimit:
      rateLimit:
        average: 10
        burst: 20
        period: 1s
        sourceCriterion:
          ipStrategy:
            # Number of trusted proxies in front of Traefik. 0 (default)
            # means the direct peer is the client.
            depth: 0
    # 50 r/s average, burst 200 — segment fetches are machine-paced.
    falcon-hls-ratelimit:
      rateLimit:
        average: 50
        burst: 200
        period: 1s
        sourceCriterion:
          ipStrategy:
            depth: 0
    falcon-inflight:
      inFlightReq:
        amount: 64
        sourceCriterion:
          ipStrategy:
            depth: 0

  services:
    falcon:
      loadBalancer:
        servers:
          - url: "http://127.0.0.1:3000"
        # Flush streamed responses promptly so live playlists and the
        # long-held LL-HLS blocking reloads are not held back by buffering
        # (../stream/hls.md "Blocking playlist reload").
        responseForwarding:
          flushInterval: 100ms
```

Traefik sets `X-Forwarded-*` by default and appends to
`X-Forwarded-For`, so no extra header configuration is needed — but see
the forwarded-headers section for `entryPoints.*.forwardedHeaders`, which
governs whether Traefik *trusts* an inbound `X-Forwarded-For` from
whatever is in front of *it*.

Container deployments express the same routers/middlewares via Docker
labels; the invariants are identical.

### Rate-limit design notes

The numbers above are a starting point, not a law — tune them against
`falcon_http_requests_total` ([../core/observability.md](../core/observability.md)).
What is *not* tunable is the shape:

- **Two buckets, never one.** A GraphQL query and an HLS segment fetch
  have request rates that differ by an order of magnitude. A wall view of
  16 cameras with 2 s segments issues ~8 segment requests/s steadily from
  a single browser, and a seek issues a burst of them; the same client
  makes a handful of API calls per minute. Metering both from one bucket
  forces a choice between a limit so high it protects nothing and a limit
  so low it breaks playback — and the failure is silent video stalls, not
  a visible error.
- **Health endpoints are exempt.** 429ing `/health/live` makes the
  container healthcheck fail ([deployment.md](deployment.md) D5) and
  restarts a perfectly healthy server. Do not put a limiter in front of a
  probe whose failure triggers a restart.
- **`nodelay` / burst, not queueing.** Queued requests hold a connection
  and a worker; for an interactive UI, rejecting excess is better than
  delaying it.
- **Per-IP keying is coarse behind NAT.** A site behind one egress IP is
  one bucket. Raise the limits or key on an authenticated identity at the
  proxy if that bites — Falcon offers no help here, by [../api/http.md](../api/http.md) D6.

### Forwarded headers and client IP

Falcon **does** consume `X-Forwarded-For`, gated on a trusted-proxy
allowlist ([../api/http.md](../api/http.md), `client_ip`). The operator's
side of that contract:

1. **The proxy must set `X-Forwarded-For`, appending rather than
   replacing.** nginx: `proxy_set_header X-Forwarded-For
   $proxy_add_x_forwarded_for` (in every `location` that proxies —
   omitting it in one location silently blanks the client IP for those
   routes). Traefik: default behavior, nothing to configure.
2. **Set `server.trusted_proxies` to the CIDR(s) the proxy connects
   from.** It is a list of CIDR strings, default **`[]`**, and empty means
   `X-Forwarded-For` is ignored entirely. Same-host proxy:

   ```toml
   [server]
   trusted_proxies = ["127.0.0.1/32", "::1/128"]
   ```

   Proxy on a container network: use that network's subnet — the shipped
   compose stack pins its network to `172.28.0.0/16` and sets
   `FALCON_SERVER__TRUSTED_PROXIES: '["172.28.0.0/16"]'` to match
   (`deploy/compose.yaml`; figment parses the bracketed env value as a
   list). A CIDR that fails to parse is a **startup** error, not a
   silently dropped rule.
3. **Until step 2 is done, client IPs do not appear anywhere.**
   Auth-failure logs ([../api/auth.md](../api/auth.md)) and admin-mutation
   audit entries ([../api/graphql.md](../api/graphql.md)) will record the
   proxy's address for every request — every failed login in the audit
   trail looks like it came from `127.0.0.1`. This is the default and it
   is deliberately fail-closed: believing an unvetted header is worse than
   logging a useless one.

**The spoofing risk, plainly.** `X-Forwarded-For` is a client-settable
header. If your proxy forwards a client-supplied `X-Forwarded-For`
unfiltered — nginx `$proxy_add_x_forwarded_for` *appends to whatever the
client sent* — then a client that sends `X-Forwarded-For: 10.9.9.9`
produces `10.9.9.9, <real-ip>` at Falcon. Falcon's rightmost-untrusted-hop
rule ([../api/http.md](../api/http.md)) is what defends against this: it
walks right to left and takes the first non-trusted entry, so the attacker's
prepended value is discarded and the real peer wins. That defense holds
**only if `trusted_proxies` lists exactly the proxies you actually run**.
Listing a broad range (`0.0.0.0/0`, or a cloud provider's whole netblock)
hands every client the ability to write arbitrary addresses into the
security log. If the proxy is directly internet-facing and you want
belt-and-braces, have it replace rather than append:
`proxy_set_header X-Forwarded-For $remote_addr`.

Falcon never uses the resolved client IP for an authorization or
rate-limit decision ([../api/http.md](../api/http.md) D7), so the worst
case of a misconfigured allowlist is wrong log fields — not wrong access.

## Decisions

- **D1 — Exactly two supported proxies: nginx and Traefik.** Each
  documented proxy is a support surface that must stay tested against the
  invariants above, so the list is deliberately minimal and covers the two
  real deployment styles: nginx for static-config, raw-performance setups;
  Traefik for dynamic container environments (label-based discovery,
  built-in ACME). **Caddy rejected**: it occupies the middle ground where
  either neighbor is strictly better — nginx beats it on raw performance
  and Traefik on dynamic-container ergonomics. Other proxies generally
  work if they satisfy the invariants, but configurations for them are
  neither shipped nor tested ([../philosophy.md](../philosophy.md) T4).
- **D2 — No in-process TLS, permanently.** Terminating TLS in Falcon would
  add certificate management, reload logic, and an ACME client to a
  single-binary surveillance server — jobs the proxy ecosystem already
  does better ([../philosophy.md](../philosophy.md) T1; assumption pinned
  as [../api/http.md](../api/http.md) A1). Rejected: rustls listener +
  ACME integration.
- **D3 — The HTTP protocol boundary: Falcon speaks plain HTTP/1.1 and
  negotiates nothing.** The browser negotiates with the proxy; the proxy
  speaks plain HTTP to Falcon over a trusted hop (A1). Therefore:
  **HTTP/2, h2c, QUIC, and HTTP/3 are the proxy's business, permanently.**
  Both supported proxies already terminate them — nginx `http2 on` /
  `listen 443 quic`, Traefik `http3` on the entrypoint — and enabling
  HTTP/3 for clients requires no change in Falcon whatsoever. This is the
  written answer to "should Falcon support HTTP/3": **no, and the feature
  is already available to every deployment via the proxy.** Rationale:
  ALPN and QUIC belong to the same layer as TLS, which D2 already places
  outside the binary; adding an h2c or QUIC listener would import
  connection-multiplexing and congestion-control surface into a
  surveillance recorder to serve one loopback hop that has no packet loss
  and no head-of-line problem worth solving. The one real consequence —
  HTTP/1.1's connection-per-request cost on the segment path — is absorbed
  by proxy upstream keepalive. Rejected: an h2c upstream listener
  (measurable only under synthetic load, real complexity), and a QUIC
  listener (a second full protocol stack, a second TLS story, in direct
  contradiction of D2).

## Assumptions

- **A1** — The proxy and Falcon share a trusted network segment (same
  host or private network); the plain-HTTP hop is not exposed. Falcon
  binds loopback by default, which suits a same-host proxy; a proxy on
  another host or in another container needs `server.bind` on an
  interface it reaches (compose sets `FALCON_SERVER__BIND=0.0.0.0:3000`).
- **A2 — Falcon consumes `X-Forwarded-For`, gated on
  `server.trusted_proxies`.** *(Reverses the previous A2, which assumed it
  never did.)* Client IPs reach Falcon's audit and auth-failure logs only
  when the proxy sets the header **and** the allowlist names the proxy's
  address; the default `[]` means the header is ignored and the proxy's
  own address is logged. The rightmost-untrusted-hop parse
  ([../api/http.md](../api/http.md)) assumes an append-style chain (A4
  there), which is what both documented proxies produce.
- **A3** — Rate-limit values in the worked examples are a starting point
  sized for a small-to-mid deployment (tens of cameras, a handful of
  concurrent operators), not a tuned production profile. An operator with
  a wall view of many tiles or a large user count is expected to raise
  them against observed `falcon_http_requests_total` rates.

## Current deviations

None.
