use super::*;

fn get() -> http::Request<axum::body::Body> {
    http::Request::builder()
        .uri("/probe")
        .body(axum::body::Body::empty())
        .unwrap()
}

/// adr/0046: the listener answers 503 with `Retry-After` while the
/// slot is empty, and serves whichever router it holds otherwise.
#[tokio::test]
async fn an_empty_slot_answers_retry_after() {
    let slot = RouterSlot::default();
    let router = slot.router();
    let res = tower::ServiceExt::oneshot(router.clone(), get())
        .await
        .unwrap();
    assert_eq!(res.status(), http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res.headers()[http::header::RETRY_AFTER], "1");

    slot.set(Some(
        Router::new().route("/probe", axum::routing::get(|| async { "one" })),
    ));
    let res = tower::ServiceExt::oneshot(router.clone(), get())
        .await
        .unwrap();
    assert_eq!(res.status(), http::StatusCode::OK);

    slot.set(Some(
        Router::new().route("/probe", axum::routing::get(|| async { "two" })),
    ));
    let res = tower::ServiceExt::oneshot(router, get()).await.unwrap();
    let body = axum::body::to_bytes(res.into_body(), 64).await.unwrap();
    assert_eq!(&body[..], b"two");
}
