#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use eyre::eyre;
use falcon_client::Client;
use jiff::Timestamp;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::api::{body, fields, printable, table};
use super::args::{CameraChangeArgs, DestinationArgs, MotionSourceArg, RemoteArgs, TlsArgs};
use super::cameras::{addition, find, update};
use super::coverage::{CoverageArgs, coverage, floored, measure, run};
use super::export::Destination;
use super::session::{Session, credential, in_clear, load, save};
use super::tls::{ClientFiles, TlsFiles};

fn url(text: &str) -> Url {
    Url::parse(text).unwrap()
}

fn args(server: Option<&str>, token_env: Option<&str>) -> RemoteArgs {
    RemoteArgs {
        server: server.map(url),
        token_env: token_env.map(str::to_owned),
        json: false,
        tls: TlsArgs::default(),
    }
}

fn session() -> Session {
    Session {
        server: url("https://falcon.example.com"),
        token: "falcon_s_saved".into(),
        tls: TlsFiles::default(),
    }
}

/// An environment variable every test process has, standing in for a token.
const SET: &str = "PATH";

#[test]
fn a_saved_session_is_sent_only_to_the_server_that_issued_it() {
    let Session { server, token, .. } = credential(&args(None, None), Ok(Some(session()))).unwrap();
    assert_eq!(server, session().server);
    assert_eq!(token, "falcon_s_saved");

    for same in ["https://falcon.example.com", "https://falcon.example.com/"] {
        assert!(credential(&args(Some(same), None), Ok(Some(session()))).is_ok());
    }
    for other in [
        "https://falcon.example.org",
        "http://falcon.example.com",
        "https://falcon.example.com:8443",
    ] {
        let refused = credential(&args(Some(other), None), Ok(Some(session())))
            .err()
            .unwrap();
        assert!(refused.to_string().contains("signed in to"), "{refused}");
    }
}

#[test]
fn a_token_from_the_environment_replaces_the_session() {
    let own = std::env::var(SET).unwrap().trim().to_owned();
    // Beside a session it goes to the session's server, or the one named.
    let Session { server, token, .. } =
        credential(&args(None, Some(SET)), Ok(Some(session()))).unwrap();
    assert_eq!((server, token), (session().server, own.clone()));
    let other = "https://other.example.com/";
    let Session { server, token, .. } =
        credential(&args(Some(other), Some(SET)), Ok(Some(session()))).unwrap();
    assert_eq!((server.as_str(), token), (other, own));
    // With both given, a session that cannot be read does not matter.
    assert!(credential(&args(Some(other), Some(SET)), Err(eyre!("no home"))).is_ok());
    assert!(credential(&args(None, Some(SET)), Ok(None)).is_err());
    let unset = credential(&args(Some(other), Some("FALCON_TEST_UNSET_X")), Ok(None));
    assert!(unset.err().unwrap().to_string().contains("not set"));
}

#[test]
fn without_a_session_or_a_token_the_answer_is_how_to_sign_in() {
    let error = credential(&args(None, None), Ok(None)).err().unwrap();
    assert!(error.to_string().contains("falcon login"), "{error}");
}

#[test]
fn saved_certificates_are_shown_only_to_the_server_they_were_saved_for() {
    let saved = TlsFiles {
        client: Some(ClientFiles {
            cert: "/saved/me.pem".into(),
            key: "/saved/me.key".into(),
        }),
        ca: Some("/saved/ca.pem".into()),
    };
    let with_tls = || {
        Ok(Some(Session {
            tls: saved.clone(),
            ..session()
        }))
    };
    let own = "https://falcon.example.com/";
    for (server, token) in [(None, None), (None, Some(SET)), (Some(own), Some(SET))] {
        let chosen = credential(&args(server, token), with_tls()).unwrap();
        assert_eq!(chosen.tls, saved);
    }
    let other = args(Some("https://falcon.example.org"), Some(SET));
    let chosen = credential(&other, with_tls()).unwrap();
    assert_eq!(chosen.tls, TlsFiles::default());

    // A named certificate replaces the saved pair whole, never half of it.
    let mut named = args(None, None);
    named.tls.client_cert = Some("/new/both.pem".into());
    let chosen = credential(&named, with_tls()).unwrap().tls;
    let both = std::path::PathBuf::from("/new/both.pem");
    assert_eq!(
        chosen.client,
        Some(ClientFiles {
            cert: both.clone(),
            key: both
        })
    );
    assert_eq!(chosen.ca, saved.ca);

    named.tls.client_cert = Some("me.pem".into());
    let relative = credential(&named, with_tls()).unwrap().tls;
    assert!(relative.client.unwrap().cert.is_absolute());
}

#[test]
fn a_session_saved_before_certificates_were_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("session.json");
    std::fs::write(&file, r#"{"server":"https://a.example/","token":"t"}"#).unwrap();
    assert_eq!(load(&file).unwrap().unwrap().tls, TlsFiles::default());
}

#[test]
fn certificates_that_cannot_be_used_say_why() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.pem");
    std::fs::write(&empty, "").unwrap();
    let ca = |path: &std::path::Path| TlsFiles {
        client: None,
        ca: Some(path.to_owned()),
    };
    let client = TlsFiles {
        client: Some(ClientFiles {
            cert: empty.clone(),
            key: empty.clone(),
        }),
        ca: None,
    };
    let secure = url("https://falcon.example.com");
    let why = |files: &TlsFiles, server| files.connect(server).err().unwrap().to_string();
    assert!(why(&ca(&empty), &secure).contains("no PEM certificate"));
    assert!(why(&ca(&dir.path().join("gone.pem")), &secure).contains("gone.pem"));
    assert!(why(&client, &secure).contains("unencrypted private key"));
    assert!(why(&ca(&empty), &url("http://falcon.example.com")).contains("not https"));
}

#[test]
fn a_session_is_kept_for_its_owner_alone_and_replaced_whole() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("falcon/session.json");
    assert!(load(&file).unwrap().is_none());
    save(&file, &session()).unwrap();
    save(
        &file,
        &Session {
            token: "falcon_s_newer".into(),
            ..session()
        },
    )
    .unwrap();
    assert_eq!(load(&file).unwrap().unwrap().token, "falcon_s_newer");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // Nothing staged is left beside it.
    assert_eq!(
        std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
        1
    );

    std::fs::write(&file, r#"{"token": "falcon_s_secret"#).unwrap();
    let Err(damaged) = load(&file) else {
        panic!("a truncated file is not a session");
    };
    assert!(!format!("{damaged:?}").contains("falcon_s_secret"));
}

#[test]
fn only_plain_http_off_this_machine_is_in_clear() {
    for safe in [
        "https://falcon.example.com",
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
        "http://localhost:8080",
    ] {
        assert!(!in_clear(&url(safe)), "{safe}");
    }
    for exposed in ["http://192.0.2.7:8080", "http://falcon.lan"] {
        assert!(in_clear(&url(exposed)), "{exposed}");
    }
}

#[test]
fn control_characters_never_reach_the_terminal() {
    assert_eq!(printable("Entrée 1"), "Entrée 1");
    assert_eq!(printable("a\u{1b}[2Jb\n"), "a\\u{1b}[2Jb\\n");
}

/// The message for `GET /api/me` answered with `response`.
async fn refusal(response: ResponseTemplate) -> String {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/me"))
        .respond_with(response)
        .mount(&server)
        .await;
    let client = Client::new(&server.uri())
        .unwrap()
        .with_bearer_auth("falcon_s_x".into());
    body(client.me().await).unwrap_err().to_string()
}

fn problem(status: u16, detail: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_raw(
        serde_json::json!({ "type": "about:blank", "status": status, "detail": detail })
            .to_string(),
        "application/problem+json",
    )
}

#[tokio::test]
async fn a_refusal_gives_the_servers_reason_and_what_to_do() {
    let forbidden = refusal(problem(403, "needs the admin permission")).await;
    assert_eq!(
        forbidden,
        "the server answered 403: needs the admin permission"
    );
    let expired = refusal(problem(401, "unauthorized")).await;
    assert!(expired.contains("falcon login"), "{expired}");
    let busy = refusal(problem(503, "busy").insert_header("retry-after", "7")).await;
    assert!(busy.ends_with("busy (try again in 7 s)"), "{busy}");
    // What a proxy in front of Falcon answers is no problem document.
    let proxy = refusal(ResponseTemplate::new(502).set_body_string("<html>")).await;
    assert!(proxy.contains("502"), "{proxy}");
}

#[tokio::test]
async fn an_unreachable_server_is_named_with_the_cause() {
    // Bound but never listened on: it refuses connections, and no other test
    // is given the port while this one runs.
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind(([127, 0, 0, 1], 0).into()).unwrap();
    let client = Client::new(&format!("http://{}", closed.local_addr().unwrap()))
        .unwrap()
        .with_bearer_auth("falcon_s_x".into());
    let error = body(client.me().await).unwrap_err().to_string();
    assert!(error.starts_with("cannot reach the server: "), "{error}");
    assert!(error.to_lowercase().contains("refused"), "{error}");
}

#[test]
fn a_table_is_as_wide_as_its_widest_cells() {
    let rows = [
        ["Front".to_owned(), "healthy".to_owned()],
        ["Entrée est".to_owned(), String::new()],
    ];
    assert_eq!(
        table(["NAME", "STATE"], rows),
        "NAME        STATE\nFront       healthy\nEntrée est\n"
    );
}

#[test]
fn fields_name_nested_members_and_leave_out_what_is_unset() {
    let value = serde_json::json!({
        "name": "Front", "state_detail": null, "settings": { "llhls": true }, "zones": [],
    });
    let mut text = String::new();
    fields(&mut text, "", &value);
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["name: Front", "settings.llhls: true", "zones: []"]);
}

#[test]
fn a_camera_request_carries_what_was_given_and_nothing_else() {
    let changes = || CameraChangeArgs {
        substream_url: Some(String::new()),
        motion_source: Some(MotionSourceArg::Both),
        motion_luma_threshold: Some(12),
        username: Some("admin".into()),
        password_env: Some(SET.into()),
        ..CameraChangeArgs::default()
    };
    let password = std::env::var(SET).unwrap();
    let settings = serde_json::json!({
        "substream_url": "", "motion_source": "both", "motion_luma_threshold": 12,
    });
    let credentials = serde_json::json!({ "username": "admin", "password": password });
    assert_eq!(
        serde_json::to_value(update(changes()).unwrap()).unwrap(),
        serde_json::json!({ "settings": settings, "credentials": credentials })
    );
    let added = addition("Front".into(), "rtsp://192.0.2.1/1".into(), changes()).unwrap();
    assert_eq!(
        serde_json::to_value(added).unwrap(),
        serde_json::json!({
            "name": "Front", "url": "rtsp://192.0.2.1/1",
            "settings": settings, "credentials": credentials,
        })
    );
    let bare = update(CameraChangeArgs::default()).unwrap();
    assert_eq!(serde_json::to_value(bare).unwrap(), serde_json::json!({}));
}

#[cfg(unix)]
#[test]
fn a_download_is_as_open_as_any_file_or_the_one_it_replaces() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("clip.mp4");
    let mode = |path: &std::path::Path| {
        let permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.mode() & 0o777
    };
    let download = |force| {
        let output = output.clone();
        let file = Destination::open(DestinationArgs { output, force }).unwrap();
        file.finish(0, None).unwrap();
    };
    // Whatever the umask of this process makes of a new file.
    let plain = dir.path().join("plain");
    std::fs::write(&plain, "").unwrap();
    download(false);
    assert_eq!(mode(&output), mode(&plain));
    for kept in [0o600, 0o640, 0o666] {
        std::fs::set_permissions(&output, std::fs::Permissions::from_mode(kept)).unwrap();
        download(true);
        assert_eq!(mode(&output), kept);
    }
}

#[test]
fn a_download_appears_whole_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let open = |name: &str, force| {
        Destination::open(DestinationArgs {
            output: dir.path().join(name),
            force,
        })
    };
    let names = || std::fs::read_dir(dir.path()).unwrap().count();

    let short = open("clip.mp4", false).unwrap().finish(3, Some(4));
    assert!(short.unwrap_err().to_string().contains("3 of 4 bytes"));
    assert_eq!(names(), 0, "nothing is left of a short download");

    // Another program takes the name while the download runs.
    let late = open("clip.mp4", false).unwrap();
    std::fs::write(dir.path().join("clip.mp4"), "theirs").unwrap();
    assert!(late.finish(0, Some(0)).is_err());
    let refused = open("clip.mp4", false).unwrap_err().to_string();
    assert!(refused.contains("--force"), "{refused}");
    let clip = dir.path().join("clip.mp4");
    assert_eq!(std::fs::read_to_string(&clip).unwrap(), "theirs");

    open("clip.mp4", true).unwrap().finish(0, None).unwrap();
    assert_eq!(std::fs::read_to_string(&clip).unwrap(), "");
    assert_eq!(names(), 1);

    std::fs::create_dir(dir.path().join("folder")).unwrap();
    assert!(open("folder", true).is_err());
    assert!(open("missing/clip.mp4", false).is_err());
}

/// A camera as the API answers with it.
fn camera(id: &str, name: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "name": name, "url": "rtsp://cam.lan/main", "transport": "tcp",
        "state": "healthy", "state_detail": null,
        "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-01T00:00:00Z",
        "settings": {
            "substream_url": null, "onvif_url": null, "onvif_events": false,
            "motion_source": "luma", "onvif_motion_hold_seconds": 5.0,
            "onvif_max_alarm_seconds": 300.0, "segment_duration_seconds": 2.0,
            "llhls": true, "part_duration_seconds": 0.5, "motion_sensitivity": 0.02,
            "motion_luma_threshold": 25, "motion_cooldown_seconds": 5.0,
            "detection_enabled": true, "face_enabled": true, "talkback_enabled": false
        },
        "has_credentials": false, "zones": [], "masks": []
    })
}

/// A server from before names were unique (adr/0089) may answer with two
/// cameras of one name. Picking either could delete the wrong footage.
#[tokio::test]
async fn a_name_an_older_server_gives_two_cameras_picks_neither() {
    let (a, b, c) = (
        "0192f7b8-7c80-7000-8000-0000000000a1",
        "0192f7b8-7c80-7000-8000-0000000000a2",
        "0192f7b8-7c80-7000-8000-0000000000a3",
    );
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/cameras"))
        .respond_with(ResponseTemplate::new(200).set_body_json([
            camera(a, "Door"),
            camera(b, "Door"),
            camera(c, "door"),
        ]))
        .mount(&server)
        .await;
    let client = Client::new(&server.uri())
        .unwrap()
        .with_bearer_auth("falcon_s_x".into());

    let error = find(&client, "Door").await.unwrap_err().to_string();
    assert!(error.contains(a) && error.contains(b), "{error}");
    assert!(!error.contains(c), "names are compared exactly: {error}");
    assert_eq!(find(&client, "door").await.unwrap().id.to_string(), c);
}

#[test]
fn an_export_is_verified_with_the_manifest_beside_it() {
    use falcon_live::manifest::{Manifest, ManifestFile, ManifestKey, Statement};
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("front.mp4");
    std::fs::write(&file, b"footage").unwrap();
    let at = |text: &str| text.parse::<jiff::Timestamp>().unwrap();
    let statement = Statement {
        file: ManifestFile {
            name: "front.mp4".into(),
            size_bytes: 7,
            sha256: hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"footage")),
        },
        range: falcon_core::ClipRange {
            camera_id: falcon_core::CameraId::new(),
            from: at("2026-12-01T08:00:00Z"),
            to: at("2026-12-01T08:10:00Z"),
        },
        timelapse: None,
        footage: Vec::new(),
    };
    let manifest = Manifest::new(statement, "Front".into(), Vec::new(), "1".into());
    let key = ManifestKey::from_pkcs8(&ManifestKey::generate().unwrap()).unwrap();
    let signed = key.sign(&manifest).unwrap();
    let beside = dir.path().join("front.mp4.manifest.json");
    std::fs::write(&beside, serde_json::to_string(&signed).unwrap()).unwrap();

    let verify = |file: &std::path::Path, manifest| {
        super::export::verify(file, &key.public(), manifest, false)
    };
    verify(&file, None).unwrap();
    let copy = dir.path().join("copy.mp4");
    std::fs::write(&copy, b"Footage").unwrap();
    assert!(verify(&copy, None).is_err(), "it has no manifest beside it");
    let refused = verify(&copy, Some(beside.as_path())).unwrap_err();
    assert!(
        refused.to_string().contains("not the one exported"),
        "{refused}"
    );
}

const DOOR: &str = "0192f7b8-7c80-7000-8000-0000000000a1";

fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

/// A server with the camera `DOOR`, whose footage is 2 s segments from the
/// start of the camera's life to 01:00, without those from 00:30 to 00:31.
/// It answers as the real one does: segments by their start, `limit` at most.
async fn recording_server() -> (MockServer, Client) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/cameras"))
        .respond_with(ResponseTemplate::new(200).set_body_json([camera(DOOR, "Door")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/cameras/{DOOR}/timeline")))
        .respond_with(|request: &wiremock::Request| {
            let query = |name: &str| {
                let mut pairs = request.url.query_pairs();
                pairs.find(|(k, _)| k == name).unwrap().1.into_owned()
            };
            let (from, to) = (at(&query("from")), at(&query("to")));
            let limit: usize = query("limit").parse().unwrap();
            let begin = at("2026-12-01T00:00:00Z").as_second();
            let segments: Vec<_> = (0..1800)
                .filter(|n| !(900..930).contains(n))
                .map(|n| (n, Timestamp::from_second(begin + n * 2).unwrap()))
                .filter(|(_, start)| (from..to).contains(start))
                .take(limit)
                .map(|(n, start)| {
                    serde_json::json!({
                        "segment_id": DOOR, "sequence": n, "started_at": start,
                        "duration_seconds": 2.0, "size_bytes": 1, "is_keyframe_aligned": true
                    })
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "camera_id": DOOR, "from": from, "to": to, "gaps": [],
                "segment_count": segments.len(), "has_more": segments.len() == limit,
                "vod_playlist_url": "https://falcon.example.com/streams/x/vod.m3u8",
                "recordings": [{
                    "recording_id": DOOR, "started_at": from, "ended_at": null,
                    "status": "active", "segments": segments
                }]
            }))
        })
        .mount(&server)
        .await;
    let client = Client::new(&server.uri())
        .unwrap()
        .with_bearer_auth("falcon_s_x".into());
    (server, client)
}

#[tokio::test]
async fn coverage_adds_up_every_page_and_finds_the_gap() {
    let (_server, client) = recording_server().await;
    let door = find(&client, "Door").await.unwrap();
    // From before the camera was added, which does not count against it.
    let (from, to) = (at("2026-11-30T12:00:00Z"), at("2026-12-01T01:00:00Z"));
    let found = measure(&client, &door, from, to).await.unwrap().unwrap();
    assert_eq!(found.from, at("2026-12-01T00:00:00Z"));
    assert!((found.recorded_seconds - 3540.0).abs() < 1e-6, "{found:?}");
    assert_eq!(found.gaps.len(), 1, "{found:?}");
    assert_eq!(found.gaps[0].from, at("2026-12-01T00:30:00Z"));
    assert_eq!(found.gaps[0].to, at("2026-12-01T00:31:00Z"));

    // A range that begins and ends inside a segment has no gap at either end.
    let (from, to) = (at("2026-12-01T00:10:01Z"), at("2026-12-01T00:20:01Z"));
    let whole = measure(&client, &door, from, to).await.unwrap().unwrap();
    assert!((whole.percent - 100.0).abs() < 1e-9, "{whole:?}");

    let before = measure(&client, &door, from, at("2026-12-01T00:00:00Z")).await;
    assert_eq!(before.unwrap(), None);
}

#[tokio::test]
async fn coverage_fails_a_camera_below_the_minimum() {
    let (_server, client) = recording_server().await;
    let args = |to: &str, min: f64| CoverageArgs {
        camera: None,
        from: Some(at("2026-12-01T00:00:00Z")),
        to: Some(at(to)),
        hours: 24,
        min: Some(min),
    };
    // 59 of 60 minutes is 98.3%.
    let hour = "2026-12-01T01:00:00Z";
    run(&client, args(hour, 98.0), false).await.unwrap();
    let error = run(&client, args(hour, 99.0), false).await.unwrap_err();
    assert!(error.to_string().contains("Door"), "{error}");
}

#[test]
fn coverage_is_not_rounded_up_to_whole() {
    assert_eq!(floored(100.0), "100.000%");
    assert_eq!(floored(99.99999), "99.999%");
}

proptest::proptest! {
    /// Against counting each second, for segments that overlap, repeat, come
    /// in any order and reach past both ends of the range.
    #[test]
    fn coverage_counts_each_second_once(
        spans in proptest::collection::vec((0_i64..160, 0_i64..30), 0..20),
    ) {
        let second = |s: i64| Timestamp::from_second(s).unwrap();
        let (from, to) = (30, 130);
        let recorded = |s: i64| spans.iter().any(|(start, len)| (*start..start + len).contains(&s));
        let found = coverage(
            second(from),
            second(to),
            spans.iter().map(|(start, len)| (second(*start), second(start + len))).collect(),
        );
        let count = (from..to).filter(|s| recorded(*s)).count();
        proptest::prop_assert!((found.recorded_seconds - count as f64).abs() < 1e-6);
        for gap in &found.gaps {
            let (start, end) = (gap.from.as_second(), gap.to.as_second());
            proptest::prop_assert!(end - start > 1);
            proptest::prop_assert!(!(start..end).any(recorded));
        }
    }
}
