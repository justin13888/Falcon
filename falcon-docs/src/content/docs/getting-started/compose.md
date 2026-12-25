---
title: "Install with Compose"
status: draft
---

One host: Falcon on SQLite and the local disk, behind Caddy, which gets TLS
certificates by itself. For Kubernetes, use [the Helm chart](helm.md).

## Start it

Needs Docker with Compose 2.20 or later.

```bash
git clone https://github.com/justin13888/Falcon && cd Falcon/deploy
echo "FALCON_MASTER_KEY=$(docker run --rm ghcr.io/justin13888/falcon generate-key)" >> .env
echo "FALCON_DOMAIN=falcon.example.com" >> .env   # default: localhost
docker compose up -d
```

**Keep a copy of `FALCON_MASTER_KEY` somewhere else.** Footage cannot be read
without it.

A public domain gets a certificate from Let's Encrypt, which must reach ports
80 and 443. `localhost` gets one from Caddy's own authority, which browsers
warn about until you trust it.

## Create the first admin

```bash
read -rs PASSWORD   # at least 8 characters; nothing is shown
printf '%s\n' "$PASSWORD" | docker compose exec -T falcon falcon admin create alice
```

The image has no `stty` to hide what is typed, so there the command takes the
password from standard input only.

Or open the web app at `https://<domain>/ui` and enter the one-time setup
token the server logged at its first start:

```bash
docker compose logs falcon | grep setup_token
```

Then [add a camera](first-camera.md).

## Settings in `.env`

| Variable | Default | |
| --- | --- | --- |
| `FALCON_MASTER_KEY` | required | the encryption master key |
| `FALCON_DOMAIN` | `localhost` | the site name Caddy serves |
| `FALCON_IMAGE` | `ghcr.io/justin13888/falcon:latest` | pin a version here |
| `FALCON_CONFIG_FILE` | `./falcon.example.toml` | the [configuration file](../reference/configuration.md) to mount |
| `FALCON_DATABASE_URL` | SQLite on the data volume | see below |
| `POSTGRES_PASSWORD` | | needed by the `postgres` profile |
| `S3_SECRET_KEY` | | needed by the `s3` profile |

Compose sets `server.public_origin`, `server.trusted_proxies` and
`database.url` itself; the same keys in the file are overridden.

## Optional services

| Profile | Adds | Also set |
| --- | --- | --- |
| `--profile postgres` | PostgreSQL 17 | `POSTGRES_PASSWORD`, and `FALCON_DATABASE_URL=postgres://falcon:PASSWORD@postgres/falcon` |
| `--profile s3` | S3-compatible storage (Versity S3 Gateway) with a `falcon` bucket | `S3_SECRET_KEY`, and the commented s3 `[storage.primary]` block of the configuration file |

## What runs

| Service | Reachable at |
| --- | --- |
| `caddy` | 80, 443, 443/udp |
| `falcon` | through Caddy only; metrics and probes on `127.0.0.1:9464` |

Data is on the `falcon-data` volume at `/app/data`: the database, the footage
and the spool. Certificates are on `caddy-data`.

The container's health check asks `/livez`, never `/readyz`: a restart does not
fix an unreachable bucket, and would interrupt recording.
