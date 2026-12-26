#![allow(clippy::unwrap_used)]

use std::net::Ipv4Addr;

use axum::Router;
use axum::body::Bytes;
use axum::routing::get;
use testkit::TestInfra;

use super::super::tests::{FlakyJobs, member};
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

    let relay = Relay::new(other, infra.repos.export_jobs.clone()).unwrap();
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
        axum::middleware::from_fn_with_state(
            Relay::new(other, infra.repos.export_jobs.clone()).unwrap(),
            relay_to_owner,
        ),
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
        Relay::new(other, infra.repos.export_jobs.clone()).unwrap(),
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
    let front = media("front", StatusCode::NOT_FOUND).layer(axum::middleware::from_fn_with_state(
        Relay::new(other.clone(), infra.repos.export_jobs.clone()).unwrap(),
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
fn only_what_one_server_has_is_sent_on() {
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
    // Whoever is asked runs the job.
    let exports = format!("/api/cameras/{id}/exports");
    assert_eq!(wanted(&Method::POST, &exports), None);
    for path in ["/api/cameras", "/api/events", "/streams/nope/vod.m3u8", "/"] {
        assert_eq!(get(path), None, "{path}");
    }
    assert_eq!(get(&format!("/api/cameras/{id}")), None);
    let export = ExportId::new();
    let job = format!("/api/exports/{export}");
    let file = format!("{job}/download");
    assert_eq!(get(&file), Some(Wanted::Export(export)));
    assert_eq!(get(&job), None, "read from the database");
    assert_eq!(wanted(&Method::DELETE, &job), None);
    let health = "/api/system/camera-health";
    assert_eq!(get(health), Some(Wanted::Measurements));
    assert_eq!(wanted(&Method::HEAD, health), None);
}

/// Issue #135: the file of an export comes from the server that made it,
/// and from there alone; one whose server cannot be reached is asked for
/// again.
#[tokio::test]
async fn an_exports_file_comes_from_the_server_that_made_it() {
    let infra = TestInfra::new().await.unwrap();
    let file = |server, status| {
        media(server, status).route("/api/exports/{id}/{*rest}", {
            get(move |request: Request| async move {
                let relayed = request.headers().contains_key(RELAYED);
                (status, format!("{server} {relayed}"))
            })
        })
    };
    let address = serve(file("holder", StatusCode::OK)).await;
    let holder = member(&infra, Some(address));
    let (silent, unreachable) = (
        member(&infra, Some(Url::parse("http://127.0.0.1:9/").unwrap())),
        member(&infra, None),
    );
    let other = member(&infra, None);
    for server in [&holder, &silent, &unreachable, &other] {
        server.beat_now().await;
    }
    let mut paths = Vec::new();
    for server in [&holder, &silent, &unreachable, &other] {
        let id = store_export(&infra, server).await;
        paths.push(format!("/api/exports/{id}/download"));
    }
    let front = file("front", StatusCode::OK).layer(axum::middleware::from_fn_with_state(
        Relay::new(other, infra.repos.export_jobs.clone()).unwrap(),
        relay_to_owner,
    ));
    let theirs = (StatusCode::OK, "holder true".to_owned());
    assert_eq!(ask(&front, &paths[0], false).await, theirs);
    let sent_on = ask(&front, &paths[0], true).await;
    assert_eq!(sent_on.1, "front true", "never sent on twice");
    for (path, why) in [(&paths[1], "did not answer"), (&paths[2], "no address")] {
        let (status, body) = ask(&front, path, false).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains(why), "{body}");
    }
    let ours = (StatusCode::OK, "front false".to_owned());
    assert_eq!(ask(&front, &paths[3], false).await, ours);
    let unknown = format!("/api/exports/{}/download", ExportId::new());
    assert_eq!(ask(&front, &unknown, false).await, ours);

    // Gone by its lease, it is asked no more.
    holder.leave_now().await;
    assert_eq!(ask(&front, &paths[0], false).await, ours);
}

/// Issue #135: while the server holding a file cannot be looked up, a
/// download is asked for again, not answered as if it were here.
#[tokio::test]
async fn an_export_whose_server_cannot_be_looked_up_is_asked_for_again() {
    let infra = TestInfra::new().await.unwrap();
    let me = member(&infra, None);
    me.beat_now().await;
    let id = store_export(&infra, &me).await;
    let jobs = FlakyJobs::over(&infra).await;
    jobs.fail("holder", false);
    let here = get(|| async { "here" });
    let front = Router::new().route("/api/exports/{id}/download", here);
    let relay = Relay::new(me, jobs.clone()).unwrap();
    let front = front.layer(axum::middleware::from_fn_with_state(relay, relay_to_owner));
    let path = format!("/api/exports/{id}/download");
    let (status, body) = ask(&front, &path, false).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("not known at the moment"), "{body}");
    jobs.recover();
    assert_eq!(ask(&front, &path, false).await.0, StatusCode::OK);
}

async fn store_export(infra: &TestInfra, holder: &Cluster) -> ExportId {
    let job = falcon_core::ExportJob {
        id: ExportId::new(),
        owner: "user:a".into(),
        range: falcon_core::ClipRange {
            camera_id: CameraId::new(),
            from: jiff::Timestamp::UNIX_EPOCH,
            to: jiff::Timestamp::UNIX_EPOCH,
        },
        timelapse: None,
        state: falcon_core::ExportState::Queued,
        created_at: jiff::Timestamp::UNIX_EPOCH,
        finished_at: None,
        expires_at: None,
    };
    let jobs = &infra.repos.export_jobs;
    assert!(jobs.insert(holder.me().unwrap(), &job).await.unwrap());
    job.id
}

/// A server whose health answer lists `cameras`, each `measured` by it.
fn health(measured: &'static str, cameras: &[CameraId]) -> Router {
    let ids: Vec<String> = cameras.iter().map(ToString::to_string).collect();
    let answer = move |headers: HeaderMap, uri: Uri| async move {
        let conditional = headers.contains_key("if-none-match");
        let entry = |id: &String| {
            serde_json::json!({
                "camera_id": id,
                "measured_since": measured,
                "relayed": headers.contains_key(RELAYED),
                "cookie": headers.contains_key("cookie"),
                "query": uri.query(),
                "conditional": conditional,
            })
        };
        let entries: Vec<_> = ids.iter().map(entry).collect();
        axum::Json(entries)
    };
    Router::new().route("/api/system/camera-health", get(answer))
}

/// Issue #135: each camera's measurements come from its recorder, whichever
/// server is asked, and a recorder that is gone leaves none: this server's
/// own entry, never an earlier answer.
#[tokio::test]
async fn measurements_come_from_each_cameras_recorder() {
    let infra = TestInfra::new().await.unwrap();
    let mut cameras = Vec::new();
    for name in ["a", "b", "c"] {
        cameras.push(infra.insert_camera(name).await.unwrap());
    }
    // The recorder answers for a camera it lost too; that one is not used.
    let recorder = member(&infra, Some(serve(health("recorder", &cameras)).await));
    let silent = member(&infra, Some(Url::parse("http://127.0.0.1:9/").unwrap()));
    let front = member(&infra, None);
    let leases = &infra.repos.camera_leases;
    // Every camera is taken before the first beat, which takes what is left.
    let servers = [&recorder, &silent, &front];
    for (server, camera) in servers.into_iter().zip(&cameras) {
        let me = server.me().unwrap();
        let ttl = Duration::from_secs(60);
        assert!(leases.claim(me, ttl, *camera).await.unwrap());
    }
    for server in servers {
        server.beat_now().await;
    }
    front.beat_now().await;
    let relay = Relay::new(front, infra.repos.export_jobs.clone()).unwrap();
    let router = health("front", &cameras)
        .layer(axum::middleware::from_fn_with_state(relay, relay_to_owner));
    let ask = async |relayed: bool| {
        let mut request = Request::builder()
            .uri("/api/system/camera-health?limit=3")
            .header("cookie", "a=b")
            .header("if-none-match", "\"x\"");
        if relayed {
            request = request.header(RELAYED, "1");
        }
        let request = request.body(Body::empty()).unwrap();
        let answer = tower::ServiceExt::oneshot(router.clone(), request);
        let body = answer.await.unwrap().into_body();
        let body = axum::body::to_bytes(body, 4096).await.unwrap();
        serde_json::from_slice::<Vec<serde_json::Value>>(&body).unwrap()
    };
    let measured = |entries: &[serde_json::Value]| {
        let by = entries.iter().map(|e| e["measured_since"].clone());
        by.collect::<Vec<_>>()
    };
    let entries = ask(false).await;
    assert_eq!(measured(&entries), ["recorder", "front", "front"]);
    let theirs = &entries[0];
    assert_eq!(theirs["camera_id"], cameras[0].to_string());
    assert_eq!(theirs["query"], "limit=3");
    assert_eq!(theirs["cookie"], true, "with the caller's credentials");
    assert_eq!(theirs["relayed"], true);
    assert_eq!(theirs["conditional"], false, "the whole answer, always");
    // Asked by another server, it answers for itself alone.
    assert_eq!(measured(&ask(true).await), ["front"; 3]);
}
