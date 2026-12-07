# Security policy

## Reporting a vulnerability

**Please do not open a public issue.** Report privately through GitHub's
[private vulnerability reporting](https://github.com/justin13888/Falcon/security/advisories/new)
on this repository.

Falcon records video of people's homes and businesses and holds the keys
that decrypt it, so a vulnerability here is not an abstract one. Include
what you need to make the problem reproducible: affected version
(`GET /version` reports it), configuration shape, and the smallest steps
that show the issue. A proof of concept helps and is not required.

This is a volunteer-maintained project with no paid security team and no
response-time commitment. What you can expect is an acknowledgement, an
honest assessment of whether it is a vulnerability, and credit in the fix
unless you would rather not be named.

## Supported versions

Falcon is pre-1.0 and only the latest release is supported. There are no
backported security fixes.

## Scope

**In scope** — anything that lets an attacker reach footage, keys, or the
API without authorization: authentication or authorization bypass in the
GraphQL surface or the OIDC verification path; encryption weaknesses in
segment storage or key handling; injection through camera-supplied data
(RTSP, ONVIF/SOAP responses, media bitstreams), which is attacker-adjacent
by nature; anything that discloses credentials, tokens, or key material in
logs, metrics, error responses, or camera doctor reports.

**Out of scope**, because they are deliberate architecture rather than
defects ([philosophy](docs/philosophy.md) T1, [api/http](docs/api/http.md)):

- **Falcon does not terminate TLS.** It expects a reverse proxy in front of
  it ([operations/reverse-proxy](docs/operations/reverse-proxy.md)). Plaintext
  on the bind address is by design.
- **Falcon is a pure OIDC resource server.** It holds no user database and
  no sessions; account security belongs to your issuer.
- **The ops bind (`server.ops_bind`, the only listener serving
  `/metrics`) is unauthenticated by design** and is scoped by network
  policy.
- **`GET /version`, `/livez`, `/readyz` and `/startupz` are
  unauthenticated by design.** The
  first is an AGPL section 13 obligation; the health probes serve
  orchestrators.
- **The `dev-noauth` build feature disables authentication**, which is its
  entire purpose. A build without the feature refuses to start with
  `auth.enabled = false`. Running a `dev-noauth` binary in production is a
  deployment mistake, not a vulnerability.
- Findings that require an attacker who already has the master key, root on
  the host, or physical access to the volume.

If you are unsure whether something is in scope, report it.
