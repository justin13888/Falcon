# falcon-api

The HTTP surface of [Falcon](../README.md): REST operations on
[Kynos](https://crates.io/crates/kynos), their OpenAPI 3.2 description
(`openapi.json`), the Server-Sent Events stream with its replay journal,
OIDC token verification, and the axum host (health probes, `/metrics`,
client-IP resolution, CORS).

Published as a library; the binary lives in `falcon-server`.

`openapi.json` is generated: run `mise run openapi` after changing an
operation, and commit the result. `mise run openapi:check` and the
`openapi` test fail on drift.

Decisions: [ADR 0001](../adr/0001-api-style.pkl) (the API style) and
[ADR 0033](../adr/0033-rest-conventions-and-an-event-journal-for-sse.pkl) (REST
conventions and the event journal).
