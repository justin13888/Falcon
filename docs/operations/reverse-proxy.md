# Reverse proxy

**Owns:** operator guidance for fronting Falcon with a reverse proxy (no source files)
**Related:** [../api/http.md](../api/http.md) (TLS assumption A1, unauthenticated surfaces A2, CORS), [../configuration.md](../configuration.md) (`server.public_origin`, `server.cors_allow_origins`, `observability.metrics_bind`), [../stream/hls.md](../stream/hls.md) (playlist/segment cache semantics), [deployment.md](deployment.md)

## Purpose

Falcon binds plain HTTP and never terminates TLS
([../api/http.md](../api/http.md) A1) — the trust chain is the reverse
proxy's job. This runbook pins the two supported proxies with literal
configurations covering the parts that are easy to get wrong: WebSocket
upgrade for GraphQL subscriptions, buffering and caching for live HLS, and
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
6. Forward-looking (LL-HLS,
   [#2](https://github.com/justin13888/Falcon/issues/2)): the client-facing
   listener should speak **HTTP/2**, and blocking playlist reloads are
   long-held GET requests — the unbuffered-playlist rule above already
   covers them.

### nginx

`/etc/nginx/conf.d/falcon.conf`, Falcon on `127.0.0.1:3000`:

```nginx
server {
    listen 443 ssl;
    http2 on;
    server_name falcon.example.com;

    ssl_certificate     /etc/nginx/tls/falcon.crt;
    ssl_certificate_key /etc/nginx/tls/falcon.key;

    # GraphQL: POST queries/mutations and WebSocket subscriptions share the
    # route. `Upgrade`/`Connection` enable the WS handshake; the read
    # timeout only needs to outlast the graphql-transport-ws ping interval.
    location /graphql {
        proxy_pass http://127.0.0.1:3000;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        proxy_read_timeout 300s;
    }

    # Live playlists: deliver immediately, never buffer or cache.
    location ~ ^/streams/.+\.m3u8$ {
        proxy_pass http://127.0.0.1:3000;
        proxy_set_header Host $host;
        proxy_buffering off;
    }

    # Everything else (segments, health, playground when enabled). Segment
    # responses carry their own Cache-Control; default proxying suffices.
    location / {
        proxy_pass http://127.0.0.1:3000;
        proxy_set_header Host $host;
    }
}
```

### Traefik

File-provider dynamic configuration (`falcon.yml`), Falcon on
`127.0.0.1:3000`; Traefik handles WebSocket upgrades transparently:

```yaml
http:
  routers:
    falcon:
      rule: "Host(`falcon.example.com`)"
      entryPoints: [websecure]
      tls: {}
      service: falcon
  services:
    falcon:
      loadBalancer:
        servers:
          - url: "http://127.0.0.1:3000"
        # Flush streamed responses promptly so live playlists and long-held
        # (future LL-HLS) requests are not held back by buffering.
        responseForwarding:
          flushInterval: 100ms
```

Container deployments express the same router/service via Docker labels;
the invariants are identical.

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

## Assumptions

- **A1** — The proxy and Falcon share a trusted network segment (same
  host or private network); the plain-HTTP hop is not exposed.
- **A2** — Falcon does not consume `X-Forwarded-*` headers today: client
  IPs appear in proxy logs, not Falcon's. Revisit if per-client audit
  logging is ever required.

## Current deviations

None.
