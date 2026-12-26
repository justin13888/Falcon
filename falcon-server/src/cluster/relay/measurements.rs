//! The camera-health answer of all the servers together (adr/0088).
//!
//! Each server measures the cameras it records and nothing stores that, so
//! the entry of a camera is asked of its recorder. One that does not answer
//! in time leaves the entry as this server has it, without measurements:
//! never with old ones.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use falcon_core::CameraId;
use futures::future::join_all;
use http::header::{
    ACCEPT_ENCODING, CONTENT_LENGTH, ETAG, HeaderName, IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH,
    IF_UNMODIFIED_SINCE, RANGE,
};
use http::{HeaderMap, StatusCode};
use serde_json::Value;
use tracing::warn;
use url::Url;

use super::{Asked, Relay, Wanted};

/// How long another server may take, connecting included. The dashboard asks
/// again every few seconds and has every other camera to show.
const PATIENCE: Duration = Duration::from_secs(3);

/// The most read of one answer. A page of cameras is far smaller.
const MAX_ANSWER: usize = 4 * 1024 * 1024;

/// What would make an answer anything but the whole list as it is now.
const CONDITIONS: [HeaderName; 6] = [
    ACCEPT_ENCODING,
    IF_MATCH,
    IF_MODIFIED_SINCE,
    IF_NONE_MATCH,
    IF_UNMODIFIED_SINCE,
    RANGE,
];

fn unconditional(headers: &mut HeaderMap) {
    for name in &CONDITIONS {
        headers.remove(name);
    }
}

/// The camera a health entry is of.
fn camera(entry: &Value) -> Option<CameraId> {
    entry.get("camera_id")?.as_str()?.parse().ok()
}

/// Answer here, with the entries of the cameras others record from them.
pub(super) async fn from_every_recorder(
    relay: &Relay,
    mut request: Request,
    next: Next,
) -> Response {
    unconditional(request.headers_mut());
    let asked = Asked::of(&request, Wanted::Measurements);
    let answer = next.run(request).await;
    if answer.status() != StatusCode::OK {
        return answer;
    }
    let (mut parts, body) = answer.into_parts();
    let Ok(body) = axum::body::to_bytes(body, MAX_ANSWER).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(mut entries) = serde_json::from_slice::<Vec<Value>>(&body) else {
        return (parts, body).into_response();
    };

    let listed: BTreeSet<CameraId> = entries.iter().filter_map(camera).collect();
    let mut recorders = relay.cluster.share().peers();
    for cameras in recorders.values_mut() {
        cameras.retain(|id| listed.contains(id));
    }
    recorders.retain(|_, cameras| !cameras.is_empty());
    let asked = &asked;
    let answers = recorders.iter().map(|(peer, cameras)| async move {
        let theirs = ask(relay, peer, asked).await.unwrap_or_else(|why| {
            warn!(%peer, error = why, "a server did not say how its cameras are doing");
            Vec::new()
        });
        theirs.into_iter().filter_map(move |entry| {
            let id = camera(&entry).filter(|id| cameras.contains(id))?;
            Some((id, entry))
        })
    });
    let mut theirs: HashMap<CameraId, Value> =
        join_all(answers).await.into_iter().flatten().collect();
    for entry in &mut entries {
        if let Some(measured) = camera(entry).and_then(|id| theirs.remove(&id)) {
            *entry = measured;
        }
    }
    parts.headers.remove(CONTENT_LENGTH);
    parts.headers.remove(ETAG);
    (parts, Body::from(Value::Array(entries).to_string())).into_response()
}

/// The same request of `peer`, which answers for its own cameras alone.
async fn ask(relay: &Relay, peer: &Url, asked: &Asked) -> Result<Vec<Value>, String> {
    let answer = async {
        let answer = relay.request(peer, asked).timeout(PATIENCE).send().await?;
        answer.error_for_status()?.bytes().await
    };
    let body = answer.await.map_err(|e| e.without_url().to_string())?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}
