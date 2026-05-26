# falcon-api

GraphQL / HTTP surface for [Falcon](../README.md).

## What it exposes

- `POST /graphql` — GraphQL HTTP transport
- `GET /graphql` (Upgrade: websocket) — GraphQL subscriptions over
  `graphql-transport-ws` and `graphql-ws`
- `GET /playground` — GraphiQL-style explorer (gated to dev configs)
- `GET /health/live` — liveness probe
- `GET /health/ready` — readiness probe
- `GET /metrics` — Prometheus exposition

## Schema sketch

```graphql
type Query {
  me: MeOut
  cameras: [Camera!]!
  camera(id: ID!): Camera
  recordings(cameraId: ID!, limit: Int, offset: Int): [Recording!]!
  recording(id: ID!): Recording
  segments(recordingId: ID!): [Segment!]!
  detectionEvents(filter: DetectionFilterInput, limit: Int, offset: Int): [DetectionEventOut!]!
  faceIdentities: [FaceIdentity!]!
  liveStream(cameraId: ID!): LiveStream!
  systemHealth: [SystemHealth!]!
  auditLog: [AuditEntry!]!  # admin-only
}

type Mutation {
  addCamera(input: AddCameraInput!): Camera!     # admin-only
  updateCamera(input: UpdateCameraInput!): Camera!
  removeCamera(id: ID!): Boolean!
  enrollFace(input: EnrollFaceInput!): FaceIdentity!
  deleteFaceIdentity(id: ID!): Boolean!
  acknowledgeDetection(eventId: ID!): Boolean!
}

type Subscription {
  detectionEvents(cameraId: ID): DetectionEventOut!
  faceMatches(cameraId: ID): FaceMatch!
  cameraStateChanged: CameraStateChange!
  segmentsWritten(cameraId: ID): SegmentWritten!
  systemHealth: SystemHealth!
}
```

## Auth

- Default: OIDC. Configure `[auth]` with `issuer`, `audience`, `client_id`;
  the `OidcVerifier` fetches `/.well-known/openid-configuration`, caches
  the JWKS, and verifies each token's signature, `aud`, `iss`, `exp`.
- `--features dev-noauth` builds skip JWT verification and inject a
  synthetic `dev` user with the `admin` role.

## Trying it locally

```bash
cargo run -p falcon-server --bin falcon --features dev-noauth -- serve
open http://localhost:3000/playground
```
