//! The generated client speaks the committed document's wire format: the
//! paths, query parameters, security schemes and status mapping it sends
//! and decodes are the ones `falcon-api/openapi.json` declares.

#![allow(clippy::expect_used, clippy::panic)]

use falcon_client::{Client, Error, ListCamerasError, ListCamerasParams, SecretString};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn version_is_unauthenticated_and_decodes_the_build_identity() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "version": "0.1.0",
            "revision": null,
            "license": "AGPL-3.0-only",
            "source_url": "https://github.com/justin13888/Falcon",
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = Client::new(&server.uri()).expect("mock server URI is http");
    let identity = client.version().await.expect("200 decodes").into_inner();

    assert_eq!(identity.version, "0.1.0");
    assert_eq!(identity.license, "AGPL-3.0-only");
    let requests = server.received_requests().await.expect("recording is on");
    assert!(
        requests
            .iter()
            .all(|r| !r.headers.contains_key("authorization")),
        "an operation with no security requirement sends no credential"
    );
}

#[tokio::test]
async fn list_cameras_sends_the_bearer_token_and_paging_query() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/cameras"))
        .and(header("authorization", "Bearer falcon_t_example"))
        .and(query_param("limit", "10"))
        .and(query_param("offset", "20"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .expect(1)
        .mount(&server)
        .await;

    let client = Client::new(&server.uri())
        .expect("mock server URI is http")
        .with_bearer_auth(SecretString::from("falcon_t_example"));
    let params = ListCamerasParams::default()
        .limit(10.try_into().expect("in range"))
        .offset(20.try_into().expect("in range"));
    let cameras = client
        .list_cameras(params)
        .await
        .expect("200 decodes")
        .into_inner();

    assert!(cameras.is_empty());
}

#[tokio::test]
async fn a_declared_problem_status_is_a_typed_api_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/cameras"))
        .respond_with(
            ResponseTemplate::new(403).set_body_raw(
                serde_json::json!({
                    "type": "about:blank",
                    "title": "Forbidden",
                    "status": 403,
                })
                .to_string(),
                "application/problem+json",
            ),
        )
        .mount(&server)
        .await;

    let client = Client::new(&server.uri())
        .expect("mock server URI is http")
        .with_bearer_auth(SecretString::from("falcon_t_example"));
    let err = client
        .list_cameras(None)
        .await
        .expect_err("403 is an error");

    match err {
        Error::Api(response) => {
            assert_eq!(response.status(), 403);
            assert!(matches!(
                response.into_inner(),
                ListCamerasError::Status403(_)
            ));
        }
        other => panic!("expected the declared 403, got {other:?}"),
    }
}
