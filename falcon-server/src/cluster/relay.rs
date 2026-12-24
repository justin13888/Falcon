//! Passing a request on to the server that records its camera (adr/0075).
//!
//! Any server answers any request, but some answers exist only where the
//! camera is recorded: live view and snapshots, from memory, and the newest
//! footage, from the spool of the chunk still being written. An export job
//! stays here, where it can be asked after, and fails when it needs that
//! footage. The other requests
//! are sent on as they came, credentials included, and the other server
//! admits them by the same accounts and keys.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use falcon_api::ClientIp;
use falcon_core::CameraId;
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

/// What a request asks of a camera.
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
}

impl Wanted {
    /// How long the other server may take to begin its answer.
    fn patience(self) -> Duration {
        match self {
            Self::Live(_) | Self::Snapshot(_) | Self::Recorded(_) => ANSWER_TIMEOUT,
            Self::Clip(_) => CLIP_TIMEOUT,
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
    client: reqwest::Client,
}

impl Relay {
    /// # Errors
    ///
    /// The HTTP client could not be built.
    pub(crate) fn new(cluster: Arc<Cluster>) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            // The other servers are this one's own, never behind a proxy.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            // Of each read, not the whole: a clip may be a long download.
            .read_timeout(CLIP_TIMEOUT)
            .build()?;
        Ok(Self { cluster, client })
    }

    fn owner(&self, id: CameraId) -> Owner {
        self.cluster.share().owner(id)
    }

    /// The answer of the server at `to`, its body passed on as it arrives.
    async fn send(&self, to: &Url, asked: Asked) -> Response {
        let mut url = to.clone();
        url.set_path(asked.uri.path());
        url.set_query(asked.uri.query());
        let sent = self
            .client
            .request(asked.method, url)
            .headers(asked.headers)
            .send();
        let why = match tokio::time::timeout(asked.patience, sent).await {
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
        warn!(peer = %to, error = why, "the server recording the camera did not answer");
        ask_again("the server recording this camera did not answer")
    }
}

/// A request to send on: everything but its body, which a GET has none of.
struct Asked {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    patience: Duration,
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
            patience: wanted.patience(),
        }
    }
}

/// The answer while a camera changes hands: a player retries a 503, where a
/// 404 would end its playback.
fn ask_again(why: &'static str) -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, [(RETRY_AFTER, "1")], why).into_response()
}

/// Answer here, or from the server that records the camera.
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
#[allow(clippy::unwrap_used)]
mod tests {
    use std::net::Ipv4Addr;

    use axum::Router;
    use axum::body::Bytes;
    use axum::routing::get;
    use testkit::TestInfra;

    use super::super::tests::member;
    use super::*;

    /// Serve `router` on a port of its own.
    async fn serve(router: Router) -> Url {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        Url::parse(&format!("http://{address}/")).unwrap()
    }

    /// Answers the media one server has: `status`, naming the server, the
    /// query it was asked and whether it was asked by another server.
    fn media(server: &'static str, status: StatusCode) -> Router {
        let answer = move |request: Request| async move {
            let relayed = request.headers().contains_key(RELAYED);
            let cookie = request.headers().get("cookie").is_some();
            let query = request.uri().query().unwrap_or_default().to_owned();
            (status, format!("{server} {query} {relayed} {cookie}"))
        };
        Router::new()
            .route("/streams/{id}/{*rest}", get(answer))
            .route("/api/cameras/{id}/snapshot", get(answer))
            .route("/api/cameras/{id}/clip", get(answer))
    }

    async fn ask(router: &Router, path: &str, relayed: bool) -> (StatusCode, String) {
        let mut request = Request::builder().uri(path).header("cookie", "a=b");
        if relayed {
            request = request.header(RELAYED, "1");
        }
        let request = request.body(Body::empty()).unwrap();
        let answer = tower::ServiceExt::oneshot(router.clone(), request)
            .await
            .unwrap();
        let status = answer.status();
        let body = axum::body::to_bytes(answer.into_body(), 1024)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// Issue #46: a server answers for a camera another one records with
    /// that server's live view, snapshot and newest footage, as asked, and
    /// with its own copy of everything it can read itself.
    #[tokio::test]
    async fn any_server_answers_for_any_camera() {
        let infra = TestInfra::new().await.unwrap();
        let camera = infra.insert_camera("porch").await.unwrap();
        let owner = serve(media("owner", StatusCode::OK)).await;
        let recorder = member(&infra, Some(owner));
        recorder.beat_now().await;
        let other = member(&infra, None);
        other.beat_now().await;
        assert!(recorder.share().owns(camera) && !other.share().owns(camera));

        let relay = Relay::new(other).unwrap();
        let front = |status| {
            media("front", status).layer(axum::middleware::from_fn_with_state(
                relay.clone(),
                relay_to_owner,
            ))
        };
        let live = format!("/streams/{camera}/live/main/playlist.m3u8?token=t&_HLS_msn=3");
        let snapshot = format!("/api/cameras/{camera}/snapshot?x=1");
        let segment = format!("/streams/{camera}/segments/7.m4s?rec=r&token=t");
        let missing = front(StatusCode::NOT_FOUND);
        for (path, query) in [
            (&live, "token=t&_HLS_msn=3"),
            (&snapshot, "x=1"),
            (&segment, "rec=r&token=t"),
        ] {
            let theirs = (StatusCode::OK, format!("owner {query} true true"));
            assert_eq!(ask(&missing, path, false).await, theirs, "{path}");
            // One that was sent on already is answered here.
            let (status, body) = ask(&missing, path, true).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(body.starts_with("front"), "{body}");
        }
        // A clip whose end is in the recorder's spool is refused with a 503.
        let clip = format!("/api/cameras/{camera}/clip?from=a&to=b");
        let refused = front(StatusCode::SERVICE_UNAVAILABLE);
        let theirs = (StatusCode::OK, "owner from=a&to=b true true".to_owned());
        assert_eq!(ask(&refused, &clip, false).await, theirs);
        for path in [&segment, &clip] {
            let (_, body) = ask(&front(StatusCode::OK), path, false).await;
            assert!(body.starts_with("front"), "its own copy: {body}");
        }
    }

    /// A clip sent on is passed through as it arrives, whatever its size, and
    /// keeps the length and range a download resumes by.
    #[tokio::test]
    async fn a_clip_is_passed_on_as_it_arrives() {
        let infra = TestInfra::new().await.unwrap();
        let camera = infra.insert_camera("porch").await.unwrap();
        let (sender, receiver) = tokio::sync::mpsc::channel::<Bytes>(1);
        let receiver = Arc::new(parking_lot::Mutex::new(Some(receiver)));
        let clip = get(move |headers: HeaderMap| {
            let mut rest = receiver.lock().take().unwrap();
            async move {
                assert_eq!(headers.get("range").unwrap(), "bytes=4-9");
                let body = Body::from_stream(futures::stream::poll_fn(move |cx| {
                    rest.poll_recv(cx).map(|b| b.map(Ok::<_, std::io::Error>))
                }));
                let headers = [("content-length", "6"), ("content-range", "bytes 4-9/10")];
                (StatusCode::PARTIAL_CONTENT, headers, body)
            }
        });
        let router = Router::new().route("/api/cameras/{id}/clip", clip);
        let recorder = member(&infra, Some(serve(router).await));
        recorder.beat_now().await;
        let other = member(&infra, None);
        other.beat_now().await;
        let front = media("front", StatusCode::SERVICE_UNAVAILABLE).layer(
            axum::middleware::from_fn_with_state(Relay::new(other).unwrap(), relay_to_owner),
        );
        let request = Request::builder()
            .uri(format!("/api/cameras/{camera}/clip"))
            .header("range", "bytes=4-9")
            .body(Body::empty())
            .unwrap();
        sender.send(Bytes::from_static(b"abc")).await.unwrap();
        // The answer is here before the other server has sent all of it.
        let answer = tower::ServiceExt::oneshot(front, request).await.unwrap();
        assert_eq!(answer.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(answer.headers()["content-length"], "6");
        assert_eq!(answer.headers()["content-range"], "bytes 4-9/10");
        sender.send(Bytes::from_static(b"def")).await.unwrap();
        drop(sender);
        let body = axum::body::to_bytes(answer.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(body, "abcdef");
    }

    /// The other server is told the address this one settled on, never one
    /// the client claims, which it would believe from a trusted peer; and no
    /// `Origin`, which this server has judged already.
    #[tokio::test]
    async fn a_request_is_sent_on_for_the_address_this_server_settled_on() {
        let infra = TestInfra::new().await.unwrap();
        let camera = infra.insert_camera("porch").await.unwrap();
        let echo = get(|headers: HeaderMap| async move {
            let forwarded = headers.get_all(FORWARDED_FOR).iter();
            let forwarded: Vec<_> = forwarded.map(|v| v.to_str().unwrap()).collect();
            let origin = headers.contains_key(ORIGIN);
            format!("{forwarded:?} {origin} {}", headers.contains_key(HOST))
        });
        let router = Router::new().route("/streams/{id}/live/{*rest}", echo);
        let recorder = member(&infra, Some(serve(router).await));
        recorder.beat_now().await;
        let other = member(&infra, None);
        other.beat_now().await;
        let front = Router::new().layer(axum::middleware::from_fn_with_state(
            Relay::new(other).unwrap(),
            relay_to_owner,
        ));
        for (settled, told) in [
            (Some(ClientIp([192, 0, 2, 7].into())), r#"["192.0.2.7"]"#),
            (None, "[]"),
        ] {
            let mut request = Request::builder()
                .uri(format!("/streams/{camera}/live/main/playlist.m3u8"))
                .header(FORWARDED_FOR, "10.0.0.1")
                .header(FORWARDED_FOR, "203.0.113.9")
                .header(ORIGIN, "https://elsewhere.example")
                .body(Body::empty())
                .unwrap();
            if let Some(ip) = settled {
                request.extensions_mut().insert(ip);
            }
            let answer = tower::ServiceExt::oneshot(front.clone(), request)
                .await
                .unwrap();
            let body = axum::body::to_bytes(answer.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(body, format!("{told} false true"));
        }
    }

    /// While a camera changes hands a player is told to ask again.
    #[tokio::test]
    async fn live_view_of_a_camera_changing_hands_is_asked_for_again() {
        let infra = TestInfra::new().await.unwrap();
        let camera = infra.insert_camera("porch").await.unwrap();
        // Nothing listens on the discard port of the loopback address.
        let gone = member(&infra, Some(Url::parse("http://127.0.0.1:9/").unwrap()));
        let other = member(&infra, None);
        let front =
            media("front", StatusCode::NOT_FOUND).layer(axum::middleware::from_fn_with_state(
                Relay::new(other.clone()).unwrap(),
                relay_to_owner,
            ));
        let live = format!("/streams/{camera}/live/main/playlist.m3u8");
        assert_eq!(other.share().owner(camera), Owner::Nobody);
        let unowned = ask(&front, &live, false).await;
        assert_eq!(unowned.0, StatusCode::SERVICE_UNAVAILABLE);

        gone.beat_now().await;
        other.beat_now().await;
        assert!(matches!(other.share().owner(camera), Owner::Peer(Some(_))));
        let silent = ask(&front, &live, false).await;
        assert_eq!(silent.0, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn only_a_cameras_media_is_sent_on() {
        let id = CameraId::new();
        let get = |path: &str| wanted(&Method::GET, path);
        assert_eq!(
            get(&format!("/streams/{id}/live/sub/master.m3u8")),
            Some(Wanted::Live(id))
        );
        assert_eq!(
            get(&format!("/streams/{id}/vod.m3u8")),
            Some(Wanted::Recorded(id))
        );
        let snapshot = format!("/api/cameras/{id}/snapshot");
        assert_eq!(get(&snapshot), Some(Wanted::Snapshot(id)));
        assert_eq!(wanted(&Method::POST, &snapshot), None);
        let clip = format!("/api/cameras/{id}/clip");
        assert_eq!(get(&clip), Some(Wanted::Clip(id)));
        // The job would then be the other server's alone to answer for.
        let exports = format!("/api/cameras/{id}/exports");
        assert_eq!(wanted(&Method::POST, &exports), None);
        for path in ["/api/cameras", "/api/events", "/streams/nope/vod.m3u8", "/"] {
            assert_eq!(get(path), None, "{path}");
        }
        assert_eq!(get(&format!("/api/cameras/{id}")), None);
    }
}
