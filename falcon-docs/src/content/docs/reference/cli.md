---
title: "Command line"
status: draft
---

One binary, `falcon`. `falcon <command> --help` lists every option.

## On the server's machine

These read the [configuration](configuration.md): `--config FILE` (`-c`) or
`FALCON_CONFIG`. In the container, run them with
`docker compose exec falcon falcon …`.

| Command | Does |
| --- | --- |
| `serve` | run the server |
| `config-validate` | check the configuration |
| `config import FILE` | write cameras and settings into the database |
| `migrate` | migrate the database |
| `admin create NAME [--role ROLE] [--all-cameras] [--password-env VAR]` | make an account, an admin by default |
| `generate-key` | print a new master key |
| `keys rotate --old-key-env VAR` or `--old-key-file PATH` | [change the master key](../operations/backup.md#replace-the-master-key). Stop the server first |
| `store status`, `store adopt [STORE]`, `store init [STORE]` | [check a store, or take one over](../concepts/storage.md#store-identity) |
| `backup verify [--read]` | [check the replicas](../operations/backup.md#check-it) |
| `backup restore [--from STORE] [--snapshot NAME]` or `[--footage-only]` | [restore from one](../operations/backup.md#restore-from-it) |
| `healthcheck [--url URL] [--timeout 2]` | ask `/livez`; the image's health check |
| `models fetch [--dir models] [--model NAME]… [--all]` | [download models](models.md) |

## From any machine

These use the API, with the rights of the account that signed in.

| Command | Does |
| --- | --- |
| `login NAME --server URL`, `logout` | begin and end a session |
| `cameras list`, `show`, `add`, `update`, `remove` | manage cameras. `remove` deletes the footage too, and needs `--yes` |
| `cameras coverage [CAMERA] [--hours 24] [--min PERCENT]` | [how much was recorded](../operations/monitoring.md#prove-that-it-records), and the gaps |
| `users list`, `show`, `create`, `update`, `delete`, `sign-out`, `grant`, `revoke` | manage accounts and the cameras they see |
| `export create CAMERA --from TIME --to TIME [--output FILE]` | cut a clip. `--speed` or `--duration` makes a timelapse |
| `export list`, `show`, `download`, `delete` | manage export jobs |
| `export key` | print the key the server signs exports with |
| `export verify FILE --key KEY` | check a download against its [signed manifest](../concepts/recording.md#signed-exports). Needs no server |

```bash
falcon export create "Front door" --from 2026-12-01T08:00:00Z \
  --to 2026-12-01T08:10:00Z --output front.mp4
```

- A download comes with its manifest, in `FILE.manifest.json`.
- Name a camera or account by its name or id.
- `--json` prints the API's answer.
- `--server URL` and `--token-env VAR` take the place of a session, for scripts
  and OIDC accounts.
- The session is in `~/.config/falcon/session.json`.
- If the server's edge [asks for a client certificate](../operations/reverse-proxy.md#client-certificates),
  sign in with `--client-cert FILE --client-key FILE`, and with
  `--ca-cert FILE` if a private CA signed the edge's own. All are PEM. The
  session remembers where the files are, so later commands need no flags.

## Finding and testing cameras

These need neither a server nor a configuration.

| Command | Does |
| --- | --- |
| `discover [--target HOST] [--onvif-user U --onvif-password-env VAR] [--toml]` | find ONVIF cameras. With credentials, also their stream URLs, and `--toml` prints them for `config import` |
| `camera doctor --url URL` | [test a camera](camera-report-v2.md) and write a report |
| `camera verify FILE` | check such a report |

Multicast does not cross subnets: use `--target` for a camera on another one.

## Exit status

`0` done, `1` failed, `2` wrong arguments. Two commands differ:

| Command | `0` | `1` | `2` | `3` |
| --- | --- | --- | --- | --- |
| `camera doctor` | passed | could not run | a check failed, or wrong arguments | warnings |
| `healthcheck` | the server is live | bad `--url` or configuration | the probe failed, or wrong arguments | |
