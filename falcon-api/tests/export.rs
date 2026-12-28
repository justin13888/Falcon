//! Clip export over HTTP (adr/0042): the inline clip and export jobs, their
//! ranged delivery, their limits, and who may see them. The exporter is a
//! fake; `falcon-live` tests the real one over stored footage.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use falcon_api::PROBLEM_BASE;
use falcon_core::{CameraId, ClipExporter as _, ExportError, ExportId};
use falcon_db::Role;
use serde_json::{Value, json};
use support::exports::clip_bytes;
use support::{ADMIN, Harness, OPERATOR, VIEWER};

const FROM: &str = "2027-01-15T08:00:00Z";
const TEN_MIN: &str = "2027-01-15T08:10:00Z";
const JUST_OVER_TEN_MIN: &str = "2027-01-15T08:10:01Z";
const SIX_HOURS: &str = "2027-01-15T14:00:00Z";
const JUST_OVER_SIX_HOURS: &str = "2027-01-15T14:00:01Z";

async fn with_footage() -> (Harness, CameraId) {
    let h = Harness::new().await;
    let camera = h.camera("front").await;
    h.exports.record(camera);
    (h, camera)
}

fn clip_path(camera: CameraId, from: &str, to: &str) -> String {
    format!("/api/cameras/{camera}/clip?from={from}&to={to}")
}

#[tokio::test]
async fn an_inline_clip_downloads_as_an_mp4_attachment() {
    let (h, camera) = with_footage().await;
    let res = h
        .client
        .get(&clip_path(camera, FROM, TEN_MIN))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_status(200)
        .assert_header("content-type", "video/mp4")
        .assert_header("accept-ranges", "bytes")
        .assert_header("content-length", "1000")
        .assert_header("etag", &format!("\"clip-{camera}\""));
    let disposition = res.header("content-disposition").unwrap();
    assert!(disposition.starts_with("attachment"), "{disposition}");
    assert!(
        disposition.contains(&format!("falcon-{camera}.mp4")),
        "{disposition}"
    );
    assert_eq!(res.bytes(), &clip_bytes());
}

#[tokio::test]
async fn a_clip_answers_a_range_and_a_matching_if_range() {
    let (h, camera) = with_footage().await;
    let path = clip_path(camera, FROM, TEN_MIN);
    let res = h
        .client
        .get(&path)
        .bearer(VIEWER)
        .header("range", "bytes=150-449")
        .send()
        .await;
    res.assert_status(206).assert_part(150, 449, 1000);
    assert_eq!(res.bytes(), &clip_bytes().slice(150..450));

    let etag = format!("\"clip-{camera}\"");
    let res = h
        .client
        .get(&path)
        .bearer(VIEWER)
        .header("range", "bytes=990-")
        .header("if-range", &etag)
        .send()
        .await;
    res.assert_status(206).assert_part(990, 999, 1000);

    // A changed clip ignores the range and sends everything.
    let res = h
        .client
        .get(&path)
        .bearer(VIEWER)
        .header("range", "bytes=990-")
        .header("if-range", "\"stale\"")
        .send()
        .await;
    res.assert_status(200);
    assert_eq!(res.bytes().len(), 1000);

    h.client
        .get(&path)
        .bearer(VIEWER)
        .header("range", "bytes=5000-")
        .send()
        .await
        .assert_status(416);
}

#[tokio::test]
async fn an_inline_clip_is_at_most_ten_minutes() {
    let (h, camera) = with_footage().await;
    let res = h
        .client
        .get(&clip_path(camera, FROM, JUST_OVER_TEN_MIN))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_problem(400, &format!("{PROBLEM_BASE}bad-request"));
    let detail = res.problem().detail.unwrap();
    assert!(detail.contains("600 s"), "{detail}");
    assert!(
        detail.contains(&format!("/api/cameras/{camera}/exports")),
        "{detail}"
    );

    h.client
        .get(&clip_path(camera, TEN_MIN, FROM))
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(400);
}

#[tokio::test]
async fn a_range_without_footage_is_not_found() {
    let h = Harness::new().await;
    let camera = h.camera("front").await;
    h.client
        .get(&clip_path(camera, FROM, TEN_MIN))
        .bearer(VIEWER)
        .send()
        .await
        .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));
}

#[tokio::test]
async fn an_ungranted_camera_is_not_found_for_clips_and_exports() {
    let (h, camera) = with_footage().await;
    let (_, token) = h.account("nina", Role::Viewer).await;
    h.client
        .get(&clip_path(camera, FROM, TEN_MIN))
        .bearer(&token)
        .send()
        .await
        .assert_status(404);
    h.client
        .post(&format!("/api/cameras/{camera}/exports"))
        .bearer(&token)
        .json(&json!({ "from": FROM, "to": TEN_MIN }))
        .send()
        .await
        .assert_status(404);
}

async fn submit(h: &Harness, camera: CameraId, token: &str, to: &str) -> Value {
    let res = h
        .client
        .post(&format!("/api/cameras/{camera}/exports"))
        .bearer(token)
        .json(&json!({ "from": FROM, "to": to }))
        .send()
        .await;
    res.assert_status(202);
    res.json()
}

fn id_of(job: &Value) -> ExportId {
    job["id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn an_export_job_is_queued_then_downloaded_once_ready() {
    let (h, camera) = with_footage().await;
    let job = submit(&h, camera, VIEWER, SIX_HOURS).await;
    assert_eq!(job["status"], "queued");
    assert_eq!(job["camera_id"], camera.to_string());
    assert!(job["download_url"].is_null());
    let id = id_of(&job);
    let path = format!("/api/exports/{id}");

    h.client
        .get(&format!("{path}/download"))
        .bearer(VIEWER)
        .send()
        .await
        .assert_problem(409, &format!("{PROBLEM_BASE}conflict"));

    h.exports.finish(id);
    let res = h.client.get(&path).bearer(VIEWER).send().await;
    res.assert_status(200);
    let ready: Value = res.json();
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["size_bytes"], 1000);
    assert_eq!(
        ready["download_url"],
        format!("https://nvr.example/api/exports/{id}/download")
    );
    assert!(ready["expires_at"].is_string());

    let res = h
        .client
        .get(&format!("{path}/download"))
        .bearer(VIEWER)
        .header("range", "bytes=0-99")
        .send()
        .await;
    res.assert_status(206).assert_part(0, 99, 1000);
    assert_eq!(res.bytes(), &clip_bytes().slice(0..100));

    let list: Value = h
        .client
        .get("/api/exports")
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(list.as_array().unwrap().len(), 1);

    h.client
        .delete(&path)
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(204);
    h.client
        .get(&path)
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(404);
}

#[tokio::test]
async fn a_job_without_footage_fails_with_its_reason() {
    let h = Harness::new().await;
    let camera = h.camera("front").await;
    let id = id_of(&submit(&h, camera, VIEWER, TEN_MIN).await);
    h.exports.finish(id);
    let job: Value = h
        .client
        .get(&format!("/api/exports/{id}"))
        .bearer(VIEWER)
        .send()
        .await
        .json();
    assert_eq!(job["status"], "failed");
    assert_eq!(job["error"], "no footage in the range");
    // Asked for its file, it says why there is none and never will be.
    let res = h
        .client
        .get(&format!("/api/exports/{id}/download"))
        .bearer(VIEWER)
        .send()
        .await;
    res.assert_problem(409, &format!("{PROBLEM_BASE}conflict"));
    let detail = res.problem().detail.unwrap();
    assert!(detail.contains("no footage in the range"), "{detail}");
}

/// Issue #135: the job says whether there is a file to fetch, not whether
/// this server still has one: the others, which have none, answer alike.
#[tokio::test]
async fn a_failed_jobs_file_is_refused_where_it_still_exists() {
    let (h, camera) = with_footage().await;
    let id = id_of(&submit(&h, camera, VIEWER, TEN_MIN).await);
    h.exports.finish(id);
    let path = format!("/api/exports/{id}/download");
    let download = async || h.client.get(&path).bearer(VIEWER).send().await;
    download().await.assert_status(200);
    h.exports.lose(id, "its server is gone");
    assert!(h.exports.download(id).is_some(), "the file is still here");
    let res = download().await;
    res.assert_problem(409, &format!("{PROBLEM_BASE}conflict"));
    let detail = res.problem().detail.unwrap();
    assert!(detail.contains("its server is gone"), "{detail}");
}

/// Issue #135: while the database the jobs are in is out of reach, every
/// route on them, the one that takes a job included, tells the client to
/// come back, and no file is handed out on this server's word alone.
#[tokio::test]
async fn jobs_out_of_reach_are_unavailable_on_every_route() {
    let (h, camera) = with_footage().await;
    let id = id_of(&submit(&h, camera, VIEWER, TEN_MIN).await);
    h.exports.finish(id);
    h.exports.cut_off();
    let job = format!("/api/exports/{id}");
    let file = format!("{job}/download");
    for request in [
        h.client.get(&file),
        h.client.get(&job),
        h.client.get("/api/exports"),
        h.client.delete(&job),
        h.client
            .post(&format!("/api/cameras/{camera}/exports"))
            .json(&json!({ "from": FROM, "to": TEN_MIN })),
    ] {
        let res = request.bearer(VIEWER).send().await;
        res.assert_problem(503, &format!("{PROBLEM_BASE}unavailable"));
        let detail = res.problem().detail.unwrap();
        assert!(detail.contains("try again"), "{detail}");
        assert!(!detail.contains("secret-db-host"), "{detail}");
    }
}

/// A fault is told from a database to wait for, and says nothing of itself.
#[tokio::test]
async fn a_fault_in_taking_a_job_is_internal() {
    let (h, camera) = with_footage().await;
    h.exports.refuse(|| {
        let cause = std::io::Error::other("secret-path");
        ExportError::Failed(falcon_core::PortError::new(cause))
    });
    let res = h
        .client
        .post(&format!("/api/cameras/{camera}/exports"))
        .bearer(VIEWER)
        .json(&json!({ "from": FROM, "to": TEN_MIN }))
        .send()
        .await;
    res.assert_problem(500, &format!("{PROBLEM_BASE}internal"));
    assert_eq!(res.problem().detail.unwrap(), "internal error");
}

#[tokio::test]
async fn an_export_is_at_most_six_hours() {
    let (h, camera) = with_footage().await;
    let res = h
        .client
        .post(&format!("/api/cameras/{camera}/exports"))
        .bearer(VIEWER)
        .json(&json!({ "from": FROM, "to": JUST_OVER_SIX_HOURS }))
        .send()
        .await;
    res.assert_problem(400, &format!("{PROBLEM_BASE}bad-request"));
    assert!(res.problem().detail.unwrap().contains("21600 s"));
}

#[tokio::test]
async fn a_timelapse_job_reports_how_it_is_sped_up() {
    let (h, camera) = with_footage().await;
    let plain = submit(&h, camera, VIEWER, TEN_MIN).await;
    assert!(plain["timelapse"].is_null());
    // The longest a ten-minute range may be asked to last is 599 s.
    for timelapse in [
        json!({ "speed": 2 }),
        json!({ "speed": 21600 }),
        json!({ "duration_seconds": 599 }),
    ] {
        let res = h
            .client
            .post(&format!("/api/cameras/{camera}/exports"))
            .bearer(VIEWER)
            .json(&json!({ "from": FROM, "to": TEN_MIN, "timelapse": timelapse }))
            .send()
            .await;
        res.assert_status(202);
        let job: Value = res.json();
        assert_eq!(job["timelapse"], timelapse);
        let read: Value = h
            .client
            .get(&format!("/api/exports/{}", id_of(&job)))
            .bearer(VIEWER)
            .send()
            .await
            .json();
        assert_eq!(read["timelapse"], timelapse);
    }
}

#[tokio::test]
async fn a_timelapse_that_is_no_speed_up_is_refused() {
    let (h, camera) = with_footage().await;
    let create = async |timelapse: Value, to: &str| {
        h.client
            .post(&format!("/api/cameras/{camera}/exports"))
            .bearer(VIEWER)
            .json(&json!({ "from": FROM, "to": to, "timelapse": timelapse }))
            .send()
            .await
    };
    // The schema refuses a number out of bounds.
    for timelapse in [
        json!({ "speed": 0 }),
        json!({ "speed": 1 }),
        json!({ "speed": 21601 }),
        json!({ "duration_seconds": 0 }),
    ] {
        create(timelapse, TEN_MIN).await.assert_status(422);
    }
    // One or the other, in whole numbers: not both, and not neither.
    for timelapse in [
        json!({ "speed": 2.5 }),
        json!({ "speed": 2, "duration_seconds": 5 }),
        json!({}),
    ] {
        let status = create(timelapse, TEN_MIN).await.status();
        assert!((400..500).contains(&u16::from(status)), "{status}");
    }
    let res = create(json!({ "duration_seconds": 600 }), TEN_MIN).await;
    res.assert_problem(400, &format!("{PROBLEM_BASE}bad-request"));
    let detail = res.problem().detail.unwrap();
    assert!(detail.contains("less than the range"), "{detail}");
    // A timelapse covers no longer a range than a clip does.
    create(json!({ "speed": 60 }), JUST_OVER_SIX_HOURS)
        .await
        .assert_status(400);
    assert!(h.exports.jobs().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_inline_clip_that_cannot_be_made_yet_is_unavailable() {
    let (h, camera) = with_footage().await;
    let refusals: [(fn() -> ExportError, &str); 2] = [
        (|| ExportError::Busy, "too many clips are being prepared"),
        // Another server's to read (adr/0075), which is asked on a 503.
        (|| ExportError::StillRecording, "still being recorded"),
    ];
    for (why, told) in refusals {
        h.exports.refuse(why);
        let res = h
            .client
            .get(&clip_path(camera, FROM, TEN_MIN))
            .bearer(VIEWER)
            .send()
            .await;
        res.assert_problem(503, &format!("{PROBLEM_BASE}unavailable"));
        let detail = res.problem().detail.unwrap();
        assert!(detail.contains(told), "{detail}");
    }
}

#[tokio::test]
async fn a_full_queue_is_unavailable() {
    let (h, camera) = with_footage().await;
    for _ in 0..4 {
        submit(&h, camera, VIEWER, TEN_MIN).await;
    }
    h.client
        .post(&format!("/api/cameras/{camera}/exports"))
        .bearer(VIEWER)
        .json(&json!({ "from": FROM, "to": TEN_MIN }))
        .send()
        .await
        .assert_problem(503, &format!("{PROBLEM_BASE}unavailable"));
}

#[tokio::test]
async fn a_job_is_seen_only_by_its_creator_and_admins() {
    let (h, camera) = with_footage().await;
    let id = id_of(&submit(&h, camera, VIEWER, TEN_MIN).await);
    let path = format!("/api/exports/{id}");
    h.exports.finish(id);

    // Another non-admin account, even one granted the camera, sees nothing.
    for token in [OPERATOR] {
        h.client
            .get(&path)
            .bearer(token)
            .send()
            .await
            .assert_status(404);
        h.client
            .get(&format!("{path}/download"))
            .bearer(token)
            .send()
            .await
            .assert_status(404);
        h.client
            .delete(&path)
            .bearer(token)
            .send()
            .await
            .assert_status(404);
        let list: Value = h
            .client
            .get("/api/exports")
            .bearer(token)
            .send()
            .await
            .json();
        assert!(list.as_array().unwrap().is_empty());
    }

    // An admin sees it.
    h.client
        .get(&path)
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(200);
    let list: Value = h
        .client
        .get("/api/exports")
        .bearer(ADMIN)
        .send()
        .await
        .json();
    assert_eq!(list.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_job_on_a_camera_no_longer_granted_is_not_found() {
    let (h, camera) = with_footage().await;
    let (user, token) = h.account("nina", Role::Viewer).await;
    h.grant(user, &[camera]).await;
    let id = id_of(&submit(&h, camera, &token, TEN_MIN).await);
    h.exports.finish(id);
    let path = format!("/api/exports/{id}");
    h.client
        .get(&path)
        .bearer(&token)
        .send()
        .await
        .assert_status(200);

    h.grant(user, &[]).await;
    h.client
        .get(&path)
        .bearer(&token)
        .send()
        .await
        .assert_status(404);
    h.client
        .get(&format!("{path}/download"))
        .bearer(&token)
        .send()
        .await
        .assert_status(404);
}

#[tokio::test]
async fn an_unknown_export_is_not_found() {
    let h = Harness::new().await;
    h.client
        .get(&format!("/api/exports/{}", ExportId::new()))
        .bearer(VIEWER)
        .send()
        .await
        .assert_problem(404, &format!("{PROBLEM_BASE}not-found"));
}

/// Who took a copy of which footage is audited: once for a download however
/// many ranges it is fetched in, and not when it is refused.
#[tokio::test]
async fn copies_of_footage_are_audited() {
    let (h, camera) = with_footage().await;
    let job = submit(&h, camera, VIEWER, SIX_HOURS).await;
    let id = id_of(&job);
    let clip = clip_path(camera, FROM, TEN_MIN);
    let export = format!("/api/exports/{id}/download");
    h.client
        .get(&export)
        .bearer(VIEWER)
        .send()
        .await
        .assert_status(409);
    h.exports.finish(id);
    for path in [&clip, &export] {
        for range in ["bytes=0-99", "bytes=100-199", "bytes=0-99"] {
            let get = h.client.get(path).bearer(VIEWER).header("range", range);
            get.send().await.assert_status(206);
        }
    }
    h.client
        .get(&clip)
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(200);

    let log = h.client.get("/api/audit-log").bearer(ADMIN).send().await;
    let log: Vec<Value> = log.json();
    let entries: Vec<_> = log
        .iter()
        .rev()
        .map(|e| {
            let text = |v: &Value| v.as_str().unwrap().to_owned();
            assert_eq!(e["footage"]["camera_id"], camera.to_string());
            let to: jiff::Timestamp = e["footage"]["to"].as_str().unwrap().parse().unwrap();
            (text(&e["action"]), text(&e["resource_id"]), to)
        })
        .collect();
    let at = |t: &str| t.parse::<jiff::Timestamp>().unwrap();
    let (id, camera) = (id.to_string(), camera.to_string());
    assert_eq!(
        entries,
        [
            ("export.create".to_owned(), id.clone(), at(SIX_HOURS)),
            ("clip.download".to_owned(), camera.clone(), at(TEN_MIN)),
            ("export.download".to_owned(), id, at(SIX_HOURS)),
            ("clip.download".to_owned(), camera, at(TEN_MIN)),
        ]
    );
    assert_ne!(log[0]["actor"], log[2]["actor"]);
}

#[tokio::test]
async fn a_ready_export_has_a_signed_manifest() {
    let (h, camera) = with_footage().await;
    let job = submit(&h, camera, VIEWER, SIX_HOURS).await;
    let id = id_of(&job);
    let path = format!("/api/exports/{id}/manifest");
    let get = async |path: &str, who: &str| h.client.get(path).bearer(who).send().await;
    get(&path, VIEWER).await.assert_status(409);
    h.exports.finish(id);

    let job: Value = get(&format!("/api/exports/{id}"), VIEWER).await.json();
    assert!(job["manifest_url"].as_str().unwrap().ends_with(&path));
    let signed: Value = get(&path, VIEWER).await.json();
    // To the space: it is what was signed.
    assert_eq!(signed["manifest"], format!("{{\"export\":  \"{id}\"}}"));
    assert_eq!(signed["signature"], "signature");
    let key: Value = get("/api/export-signing-key", VIEWER).await.json();
    assert_eq!(key["public_key"], signed["public_key"]);

    let (_, other) = h.account("nina", Role::Viewer).await;
    get(&path, &other).await.assert_status(404);
    h.exports.lose(id, "gone");
    get(&path, VIEWER).await.assert_status(409);
}

#[tokio::test]
async fn an_export_the_server_could_not_sign_says_so() {
    let (h, camera) = with_footage().await;
    let from = "1970-01-01T00:00:00Z";
    let body = json!({ "from": from, "to": "1970-01-01T01:00:00Z" });
    let exports = format!("/api/cameras/{camera}/exports");
    let job = h.client.post(&exports).bearer(VIEWER).json(&body).send();
    let id = id_of(&job.await.json());
    h.exports.finish(id);
    let path = format!("/api/exports/{id}/manifest");
    let refused = h.client.get(&path).bearer(VIEWER).send().await;
    refused.assert_status(409);
    let download = format!("/api/exports/{id}/download");
    let file = h.client.get(&download).bearer(VIEWER).send().await;
    file.assert_status(200);
}
