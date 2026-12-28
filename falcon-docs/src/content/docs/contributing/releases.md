---
title: "Releases"
status: draft
---

1. release-plz keeps a release pull request open, with the next version and the
   changelog, made from the commit titles on `master`.
2. Its checks include the CPU budget and the end-to-end tests.
3. Merging it tags `vX.Y.Z`, which publishes everything below.

| Published | Where |
| --- | --- |
| Images for amd64 and arm64 | `ghcr.io/justin13888/falcon` |
| Helm chart, same version | `oci://ghcr.io/justin13888/charts/falcon` |
| Static binaries for Linux | the GitHub release |
| This site | with the release |

The server, web app, command line and chart share one version. Falcon stays
at 0.x until 1.0, and a breaking change raises the minor version. Release
candidates (`vX.Y.Z-rc.N`) do not move `latest`.

## Release candidates

A version with a suffix, such as `0.1.0-rc.1`, stays a candidate: each release
pull request then raises the last number. To publish the release itself, set
`version` in the root `Cargo.toml` to `0.1.0` in a pull request of its own, then
merge the release pull request that follows.

Helm passes over candidates unless one is named:

```bash
helm install falcon oci://ghcr.io/justin13888/charts/falcon --version 0.1.0-rc.1
```
