---
title: "Reverse proxy and edge"
status: draft
---

Falcon speaks plain HTTP (1.1 and h2c) and never does TLS. Something in front
of it must. Compose ships Caddy (`deploy/Caddyfile`), and the Helm chart
renders an Ingress or a Gateway API route.

## Any edge must

1. **Match `server.public_origin`**, scheme included. Falcon builds playlist
   URLs from it.
2. **Not buffer.** The event stream and low-latency playlists are answered
   piece by piece. Turn response buffering off.
3. **Wait long enough**: playlist requests are held for up to 15 s, the first of a
   stream that has to start longest; the event stream sends something every
   15 s; talk-back takes as long as the sound. Allow 30 s or more.
4. **Add no caching and no CORS headers.** Falcon sends its own
   (`server.cors_allow_origins`).
5. **Not expose port 9464**, which has metrics and probes and no
   authentication.
6. **Set `X-Forwarded-For`**, and be listed in `server.trusted_proxies`.
7. **Speak HTTP/2 to browsers**: low-latency playback needs several requests at
   once.
8. **Not log the query string of `/streams/`**: it carries a token that opens a
   camera for 10 minutes.

## Client addresses

```toml
[server]
trusted_proxies = ["127.0.0.1/32", "::1/128"]
```

Falcon believes `X-Forwarded-For` only from these addresses. The default is
none, so logs and the sign-in lockout see the proxy as every client.

**List exactly the proxies you run.** With a wider range anybody can put a
false address in your logs.

## Client certificates

The edge can ask every client for a certificate (mTLS), so a device without
one never reaches Falcon. Falcon needs no setting for it, and its accounts work
as before: the certificate does not sign anybody in.

In Caddy, inside the site's block:

```caddyfile
tls {
	client_auth {
		mode require_and_verify
		trust_pool file /etc/caddy/clients-ca.pem
	}
}
```

With ingress-nginx, set `ingress.annotations`. The secret holds the CA as
`ca.crt`:

```yaml
nginx.ingress.kubernetes.io/auth-tls-verify-client: "on"
nginx.ingress.kubernetes.io/auth-tls-secret: falcon/clients-ca
```

- Ask for it on every path. Playlists and segments come from the same address
  as the API.
- The [command line](../reference/cli.md#from-any-machine) presents one with
  `--client-cert`.
- Browsers use a certificate installed on the device. The web app added to an
  iPhone's Home Screen is untested with one.

## Kubernetes

The chart cannot set these, because they differ by controller:

| | Ingress | Gateway API |
| --- | --- | --- |
| Buffering off, long timeouts | `ingress.annotations` | `httpRoute.timeouts.request: 0s` |
| `trustedProxies` | the CIDR the controller's pods connect from | the same |

## Rate limits

Falcon limits [failed sign-ins](accounts.md#sign-in) and nothing else, and
neither edge adds a limit. If you add one, give `/streams/` its own, much
higher than the API's: one page of 16 cameras makes many requests a second.
