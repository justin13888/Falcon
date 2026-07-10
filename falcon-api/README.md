# falcon-api

GraphQL / HTTP surface for [Falcon](../README.md): the async-graphql schema,
OIDC token verification, and the axum router (GraphQL over HTTP + WebSocket
subscriptions, playground, health probes, and `/metrics`).

Published as a library; the binary lives in `falcon-server`.

Design is owned by the docs — do not duplicate it here:

- Schema, types, and scalars: [`docs/api/graphql.md`](../docs/api/graphql.md)
- Authentication and WS auth: [`docs/api/auth.md`](../docs/api/auth.md)
- Routes and HTTP error mapping: [`docs/api/http.md`](../docs/api/http.md)
