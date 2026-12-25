use std::path::Path;

use falcon_core::{CameraId, KeyVaultConfig};
use falcon_storage::{Envelope, MemoryDekStore, build_key_vault};
use jiff::Timestamp;
use tracing_subscriber::fmt::format::FmtSpan;

use super::access::stream_key;
use super::*;
use falcon_api::StreamKey;

/// A process's own sealer, over its own data key store, on the master
/// key in `path`.
fn sealer(path: &Path) -> CredentialSealer {
    let vault = build_key_vault(&KeyVaultConfig::File { path: path.into() });
    CredentialSealer::new(Arc::new(Envelope::new(
        vault,
        Arc::new(MemoryDekStore::default()),
    )))
}

/// adr/0068: a replica, or this process after a restart, takes the
/// tokens signed under the same master key, and only those.
#[tokio::test]
async fn stream_tokens_follow_the_master_key() {
    let dir = tempfile::tempdir().unwrap();
    let [ours, theirs] = [1, 2].map(|byte: u8| {
        let path = dir.path().join(format!("{byte}.key"));
        std::fs::write(&path, [byte; 32]).unwrap();
        path
    });
    let (camera, now) = (CameraId::new(), Timestamp::now());
    let (first, second) = (
        stream_key(&sealer(&ours)).await,
        stream_key(&sealer(&ours)).await,
    );
    for (signer, reader) in [(&first, &second), (&second, &first)] {
        let (token, _) = signer.issue(camera, now);
        assert_eq!(reader.verify(&token, camera, now), Ok(()));
    }
    let (token, _) = first.issue(camera, now);
    let foreign = stream_key(&sealer(&theirs)).await;
    assert!(foreign.verify(&token, camera, now).is_err());
    // The master key itself signs nothing.
    assert!(
        StreamKey::new(&[1; 32])
            .verify(&token, camera, now)
            .is_err()
    );
}

/// Without a master key each process signs with a key of its own.
#[tokio::test]
async fn without_a_master_key_tokens_are_the_process_s_own() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.key");
    let (camera, now) = (CameraId::new(), Timestamp::now());
    let (first, second) = (
        stream_key(&sealer(&missing)).await,
        stream_key(&sealer(&missing)).await,
    );
    let (token, _) = first.issue(camera, now);
    assert_eq!(first.verify(&token, camera, now), Ok(()));
    assert!(second.verify(&token, camera, now).is_err());
}

/// Everything the request tracing logs of a media request, at the most
/// verbose level and for one that fails, names its path and no token.
#[tokio::test]
async fn request_logs_leave_out_the_stream_token() {
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(FmtSpan::FULL)
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let path = "/streams/0190a5c0-0000-7000-8000-000000000000/vod.m3u8";
    let router = Router::new()
        .route(
            path,
            axum::routing::get(|| async { http::StatusCode::INTERNAL_SERVER_ERROR }),
        )
        .layer(request_tracing());
    let request = http::Request::builder()
        .uri(format!("{path}?start=1&token=1900000000.the-mac"))
        .body(axum::body::Body::empty())
        .unwrap();
    tower::ServiceExt::oneshot(router, request).await.unwrap();

    let logged = std::fs::read_to_string(log.path()).unwrap();
    assert!(
        logged.contains(path) && logged.contains("response failed"),
        "{logged}"
    );
    assert!(
        !logged.contains("token") && !logged.contains("the-mac"),
        "{logged}"
    );
}
