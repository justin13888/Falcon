---
title: "Upgrades"
status: draft
---

**Falcon is before 1.0: a minor version can break things.** Read the entries
marked BREAKING in the
[changelog](https://github.com/justin13888/Falcon/blob/master/CHANGELOG.md)
first. Only the latest release gets fixes.

## Upgrade

1. [Back up](backup.md) the database.
2. Check your configuration with the new version. An unknown key is an error:

   ```bash
   docker run --rm -e FALCON_MASTER_KEY -v ./config.toml:/etc/falcon/config.toml:ro \
     ghcr.io/justin13888/falcon:X.Y.Z config-validate
   ```

3. Change the version:

   | | |
   | --- | --- |
   | Compose | `FALCON_IMAGE=ghcr.io/justin13888/falcon:X.Y.Z` in `.env`, then `docker compose up -d` |
   | Helm | `helm upgrade falcon oci://ghcr.io/justin13888/charts/falcon --version X.Y.Z -f your-values.yaml` |

4. Watch it start: `curl localhost:9464/startupz` lists the steps. The database
   is migrated first, which takes time on a large one.

Pin a version rather than `latest`.

## Cameras that share a name

A camera's name belongs to one camera. An older version let several share one:
the upgrade renames all but the oldest, `Door` to `Door 2`, or the next number
that is free. Footage, groups, grants and alert rules stay with their camera.
Each rename is a warning in the log as the server first starts (or in the output
of `falcon migrate`), and a `camera.rename` in the audit log with both names. Give
a renamed camera a better name in its settings, and correct scripts that use the
old one.

## Go back

Migrations run one way, and an older version refuses a database that a newer
one has migrated. **Restore the backup from before the upgrade**, then start the
old version. Footage recorded since is not in it.

## What an upgrade interrupts

- **One server**: recording stops while it restarts.
- A stopping server stores its last footage first, for up to 40 s. Compose and
  the chart allow 60. With plain Docker, use `docker stop -t 60`.
- **[High availability](../concepts/high-availability.md)**: each server hands
  its cameras over as it stops, and a camera misses what it takes to
  reconnect.

To run migrations by hand, set `database.auto_migrate = false` and run
`falcon migrate`.

## Moving an old configuration file

Cameras and detection settings used to be in the configuration file, and
Falcon now refuses to start with them there. Import the old file once, then
delete those sections:

```bash
falcon config import old-falcon.toml
```
