//! Passing a request on to the server that can answer it (adr/0075).
//!
//! Any server answers any request, but some answers exist only where the
//! camera is recorded: live view, snapshots and measurements, from memory,
//! and the newest footage, from the spool of the chunk still being written.
//! The file of an export exists only where its job ran (adr/0088); a job that
//! needs footage from another server's spool fails. These requests are sent
//! on as they came, credentials included, and the other server admits them
//! by the same accounts and keys.

mod measurements;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use falcon_api::ClientIp;
use falcon_core::{CameraId, ExportId};
use falcon_db::ExportJobRepo;
use http::header::{
    CONNECTION, CONTENT_LENGTH, HOST, HeaderName, HeaderValue, ORIGIN, RETRY_AFTER, TE,
    TRANSFER_ENCODING, UPGRADE,
};
use http::{HeaderMap, Method, StatusCode, Uri};
use tracing::warn;
use url::Url;

use super::{Cluster, Owner};

/// Marks a request another server sent on. It is answered here whatever
/// this one thinks of who records the camera, so none goes in circles.
const RELAYED: HeaderName = HeaderName::from_static("x-falcon-relayed");
const FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

/// How long to wait for a connection. A server that just died does not
/// answer, and a player is better off asking again.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// How long an answer may take to begin: a live playlist is held until the
/// media it was asked for exists.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
/// The same for a clip, all of whose footage is read before it begins. Also
/// how long any answer may pause once begun.
const CLIP_TIMEOUT: Duration = Duration::from_secs(120);

/// Headers of one connection, which the next has its own of.
const OF_THE_CONNECTION: [HeaderName; 5] = [CONNECTION, HOST, TE, TRANSFER_ENCODING, UPGRADE];

/// What a request asks that this server may not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    /// Live view, which only its recorder has.
    Live(CameraId),
    /// The picture now, which only its recorder has.
    Snapshot(CameraId),
    /// Footage, which anybody can read unless it is in the chunk still being
    /// written.
    Recorded(CameraId),
    /// Footage as one file. Refused here, not cut short, when its end is in
    /// the chunk still being written.
    Clip(CameraId),
    /// The file of an export job, which only the server that ran it has.
    Export(ExportId),
    /// How the cameras are doing, which the recorder of each measures.
    Measurements,
}

impl Wanted {
    /// How long the other server may take to begin its answer.
    fn patience(self) -> Duration {
        match self {
            Self::Clip(_) => CLIP_TIMEOUT,
            _ => ANSWER_TIMEOUT,
        }
    }

    /// What the client is told when the other server does not answer.
    fn unanswered(self) -> &'static str {
        match self {
            Self::Export(_) => "the server holding this export did not answer",
            _ => "the server recording this camera did not answer",
        }
    }
}

fn wanted(method: &Method, path: &str) -> Option<Wanted> {
    if method != Method::GET && method != Method::HEAD {
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/cameras/") {
        let (id, rest) = rest.split_once('/')?;
        let id = id.parse().ok()?;
        return match rest {
            "snapshot" => Some(Wanted::Snapshot(id)),
            "clip" => Some(Wanted::Clip(id)),
            _ => None,
        };
    }
    if path == "/api/system/camera-health" {
        return (method == Method::GET).then_some(Wanted::Measurements);
    }
    if let Some(rest) = path.strip_prefix("/api/exports/") {
        let id = rest
            .strip_suffix("/download")
            .or_else(|| rest.strip_suffix("/manifest"))?;
        return Some(Wanted::Export(id.parse().ok()?));
    }
    let (id, rest) = path.strip_prefix("/streams/")?.split_once('/')?;
    let id = id.parse().ok()?;
    Some(if rest.starts_with("live/") {
        Wanted::Live(id)
    } else {
        Wanted::Recorded(id)
    })
}

/// Sends requests on. One client, so connections are kept.
#[derive(Clone)]
pub(crate) struct Relay {
    cluster: Arc<Cluster>,
    exports: Arc<dyn ExportJobRepo>,
    client: reqwest::Client,
}

impl Relay {
    /// # Errors
    ///
    /// The HTTP client could not be built.
    pub(crate) fn new(
        cluster: Arc<Cluster>,
        exports: Arc<dyn ExportJobRepo>,
    ) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            // The other servers are this one's own, never behind a proxy.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            // Of each read, not the whole: a clip may be a long download.
            .read_timeout(CLIP_TIMEOUT)
            .build()?;
        Ok(Self {
            cluster,
            exports,
            client,
        })
    }

    fn owner(&self, id: CameraId) -> Owner {
        self.cluster.share().owner(id)
    }

    /// Where an export's file is, unless it is here, or nowhere.
    async fn holder(&self, id: ExportId) -> Result<Option<Url>, Response> {
        let holder = self.exports.holder(id).await.map_err(|e| {
            warn!(export_id = %id, error = %e, "could not look up which server holds an export");
            ask_again("which server holds this export is not known at the moment")
        })?;
        let Some(holder) = holder.filter(|h| Some(h.replica) != self.cluster.me()) else {
            return Ok(None);
        };
        let address = holder.address.and_then(|raw| Url::parse(&raw).ok());
        address.map(Some).ok_or_else(|| {
            ask_again("another server holds this export, and gave no address to reach it at")
        })
    }

    /// `asked`, of the server at `to`.
    fn request(&self, to: &Url, asked: &Asked) -> reqwest::RequestBuilder {
        let mut url = to.clone();
        url.set_path(asked.uri.path());
        url.set_query(asked.uri.query());
        self.client
            .request(asked.method.clone(), url)
            .headers(asked.headers.clone())
    }

    /// The answer of the server at `to`, its body passed on as it arrives.
    async fn send(&self, to: &Url, asked: Asked) -> Response {
        let sent = self.request(to, &asked).send();
        let why = match tokio::time::timeout(asked.wanted.patience(), sent).await {
            Ok(Ok(answer)) => {
                let (mut parts, body) = http::Response::from(answer).into_parts();
                OF_THE_CONNECTION.iter().for_each(|name| {
                    parts.headers.remove(name);
                });
                return (parts.status, parts.headers, Body::new(body)).into_response();
            }
            // Without its URL, which may hold a stream token.
            Ok(Err(e)) => e.without_url().to_string(),
            Err(late) => late.to_string(),
        };
        let told = asked.wanted.unanswered();
        warn!(peer = %to, error = why, "{told}");
        ask_again(told)
    }
}

/// A request to send on: everything but its body, which a GET has none of.
struct Asked {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    wanted: Wanted,
}

impl Asked {
    fn of(request: &Request, wanted: Wanted) -> Self {
        let mut headers = request.headers().clone();
        for name in OF_THE_CONNECTION.iter().chain([&CONTENT_LENGTH]) {
            headers.remove(name);
        }
        // This server answers the browser's cross-origin check.
        headers.remove(ORIGIN);
        headers.insert(RELAYED, HeaderValue::from_static("1"));
        // The address this server settled on, not what the client claims.
        headers.remove(FORWARDED_FOR);
        if let Some(ClientIp(ip)) = request.extensions().get()
            && let Ok(ip) = HeaderValue::from_str(&ip.to_string())
        {
            headers.insert(FORWARDED_FOR, ip);
        }
        Self {
            method: request.method().clone(),
            uri: request.uri().clone(),
            headers,
            wanted,
        }
    }
}

/// The answer while a camera changes hands: a player retries a 503, where a
/// 404 would end its playback.
fn ask_again(why: &'static str) -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, [(RETRY_AFTER, "1")], why).into_response()
}

/// Answer here, or from the server that can.
pub(crate) async fn relay_to_owner(
    State(relay): State<Relay>,
    request: Request,
    next: Next,
) -> Response {
    let wanted = match wanted(request.method(), request.uri().path()) {
        Some(wanted) if !request.headers().contains_key(RELAYED) => wanted,
        _ => return next.run(request).await,
    };
    match wanted {
        Wanted::Measurements => measurements::from_every_recorder(&relay, request, next).await,
        Wanted::Export(id) => match relay.holder(id).await {
            Ok(Some(peer)) => relay.send(&peer, Asked::of(&request, wanted)).await,
            Ok(None) => next.run(request).await,
            Err(answer) => answer,
        },
        Wanted::Live(id) | Wanted::Snapshot(id) => match relay.owner(id) {
            Owner::Peer(Some(peer)) => relay.send(&peer, Asked::of(&request, wanted)).await,
            Owner::Nobody if matches!(wanted, Wanted::Live(_)) => {
                let answer = next.run(request).await;
                if answer.status() == StatusCode::NOT_FOUND {
                    ask_again("no server records this camera at the moment")
                } else {
                    answer
                }
            }
            Owner::Me | Owner::Peer(None) | Owner::Nobody => next.run(request).await,
        },
        Wanted::Recorded(id) | Wanted::Clip(id) => {
            let asked = Asked::of(&request, wanted);
            let answer = next.run(request).await;
            let failed =
                answer.status() == StatusCode::NOT_FOUND || answer.status().is_server_error();
            match relay.owner(id) {
                Owner::Peer(Some(peer)) if failed => relay.send(&peer, asked).await,
                _ => answer,
            }
        }
    }
}

#[cfg(test)]
mod tests;
