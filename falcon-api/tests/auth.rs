//! Authorization negative tests (api/auth.md): a viewer-role user is denied
//! every admin-gated field with `FORBIDDEN`, an unauthenticated request is
//! denied resolver access with `UNAUTHENTICATED`, and a request with no
//! `Authorization` header is rejected 401 by the HTTP layer *before* any
//! schema work. The WS `connection_init` rejection path is unit-tested at its
//! seam (`resolve_ws_user` in `falcon-api/src/routes.rs`).

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use async_graphql::Request;
use falcon_api::{
    ApiState, FalconSchema, GraphQLContext, NoAuthVerifier, User, api_router, build_schema,
    test_user,
};
use falcon_live::HlsRegistry;
use testkit::TestInfra;
use url::Url;

/// Build a schema over fresh in-memory infra, optionally attaching an
/// authenticated [`User`] as schema-level data (as the HTTP layer would per
/// request). `None` models a request that carried no user at all.
async fn schema_with_user(user: Option<User>) -> FalconSchema {
    let infra = TestInfra::new().await.unwrap();
    let gctx = GraphQLContext {
        repositories: infra.repos.clone(),
        event_bus: infra.bus.clone(),
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
        matcher: Arc::new(falcon_vision::CosineFaceMatcher::new(
            Arc::new(infra.repos.clone()),
            0.9,
        )),
        camera_lifecycle: Arc::new(falcon_api::NoopCameraLifecycle),
        ptz: Arc::new(falcon_api::NoPtzBackend),
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let mut builder = build_schema().data(gctx);
    if let Some(user) = user {
        builder = builder.data(user);
    }
    builder.finish()
}

/// Execute `query` and return the `extensions.code` of the first error,
/// asserting there is exactly one error (the auth gate, nothing downstream).
async fn sole_error_code(schema: &FalconSchema, query: &str) -> String {
    let resp = schema.execute(Request::new(query)).await;
    assert_eq!(
        resp.errors.len(),
        1,
        "expected exactly one (auth) error for {query}: {:?}",
        resp.errors
    );
    let json = serde_json::to_value(&resp).unwrap();
    let code = json["errors"][0]["extensions"]["code"].as_str();
    assert!(code.is_some(), "error carries no extensions.code: {json}");
    code.unwrap().to_string()
}

/// Every admin-gated field in the schema: the `auditLog` query plus the five
/// admin mutations. Arguments are syntactically valid but dummy — the role
/// gate runs before any argument is parsed or repository touched.
const ADMIN_GATED_FIELDS: [(&str, &str); 6] = [
    ("auditLog", "{ auditLog { id } }"),
    (
        "addCamera",
        r#"mutation { addCamera(input: { name: "cam", url: "rtsp://cam/stream" }) { id } }"#,
    ),
    (
        "updateCamera",
        r#"mutation { updateCamera(input: { id: "dummy" }) { id } }"#,
    ),
    ("removeCamera", r#"mutation { removeCamera(id: "dummy") }"#),
    (
        "enrollFace",
        r#"mutation { enrollFace(input: { name: "alice", embedding: [0.1] }) { id } }"#,
    ),
    (
        "deleteFaceIdentity",
        r#"mutation { deleteFaceIdentity(id: "dummy") }"#,
    ),
];

#[tokio::test]
async fn viewer_role_is_forbidden_on_every_admin_gated_field() {
    let schema = schema_with_user(Some(test_user("viewer-1", &["viewer"]))).await;
    for (field, query) in ADMIN_GATED_FIELDS {
        assert_eq!(
            sole_error_code(&schema, query).await,
            "FORBIDDEN",
            "field `{field}` must deny a viewer-role user with FORBIDDEN"
        );
    }
}

/// The FORBIDDEN above comes from the role gate, not some broader breakage:
/// the same viewer-role user passes `require_user` fields.
#[tokio::test]
async fn viewer_role_can_read_non_admin_fields() {
    let schema = schema_with_user(Some(test_user("viewer-1", &["viewer"]))).await;
    let resp = schema.execute(Request::new("{ cameras { id } }")).await;
    assert!(
        resp.errors.is_empty(),
        "viewer must read `cameras`: {:?}",
        resp.errors
    );
}

#[tokio::test]
async fn missing_user_is_unauthenticated_on_require_user_fields() {
    let schema = schema_with_user(None).await;
    assert_eq!(
        sole_error_code(&schema, "{ cameras { id } }").await,
        "UNAUTHENTICATED",
        "`cameras` without an authenticated user must be UNAUTHENTICATED"
    );
    assert_eq!(
        sole_error_code(
            &schema,
            r#"mutation { acknowledgeDetection(eventId: "dummy") }"#
        )
        .await,
        "UNAUTHENTICATED",
        "`acknowledgeDetection` without a user must be UNAUTHENTICATED"
    );
}

/// Admin-gated fields are also UNAUTHENTICATED (not FORBIDDEN) with no user:
/// `require_role` calls `require_user` first.
#[tokio::test]
async fn missing_user_is_unauthenticated_on_admin_gated_fields() {
    let schema = schema_with_user(None).await;
    assert_eq!(
        sole_error_code(&schema, "{ auditLog { id } }").await,
        "UNAUTHENTICATED"
    );
}

/// The pre-execution 401 (`falcon-api/src/routes.rs` `graphql_handler`): with
/// `dev_noauth: false` and no `Authorization` header, the HTTP layer rejects
/// the request before the schema executes — a plain-text 401, not a GraphQL
/// error document.
#[tokio::test]
async fn anonymous_http_request_is_401_before_schema_execution() {
    let schema = schema_with_user(None).await;
    let state = ApiState {
        schema,
        verifier: Arc::new(NoAuthVerifier),
        metrics: None,
        enable_playground: false,
        dev_noauth: false,
        readiness: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, api_router(state)).await.unwrap();
    });

    let resp = reqwest::Client::new()
        .post(format!("{base}/graphql"))
        .json(&serde_json::json!({ "query": "{ cameras { id } }" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    let body = resp.text().await.unwrap();
    assert_eq!(
        body, "missing or invalid Authorization header",
        "the 401 is the HTTP layer's plain-text rejection, not a GraphQL response"
    );
}

/// A malformed `Authorization` header (no `Bearer ` prefix) is also a
/// pre-execution 401.
#[tokio::test]
async fn malformed_authorization_header_is_401() {
    let schema = schema_with_user(None).await;
    let state = ApiState {
        schema,
        verifier: Arc::new(NoAuthVerifier),
        metrics: None,
        enable_playground: false,
        dev_noauth: false,
        readiness: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, api_router(state)).await.unwrap();
    });

    let resp = reqwest::Client::new()
        .post(format!("{base}/graphql"))
        .header("Authorization", "Token abc")
        .json(&serde_json::json!({ "query": "{ cameras { id } }" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
}
