//! `GET /api/events/stream`: a client that reconnects with `Last-Event-ID`
//! receives exactly what was journaled after it (adr/0033).
//!
//! Each test cancels the API's shutdown token first. The stream still
//! delivers everything it owes, the replay included, and then ends instead
//! of waiting for live events, which keeps the response bounded.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use falcon_api::run_journal_writer;
use falcon_core::{
    AudioClass, AudioEvent, CameraId, Event, EventPayload, EvictionLimit, FaceLabel, FaceSeenEvent,
    FaceSightingId, FaceSightingRow, FootageEvictedEvent, HealthStatus, SystemHealthEvent,
};
use jiff::Timestamp;
use kynos::test::TestEvent;
use serde_json::Value;
use support::{Harness, VIEWER};
use tokio_util::sync::CancellationToken;

fn health(component: &str) -> Event {
    Event::new(EventPayload::SystemHealth(SystemHealthEvent {
        component: component.into(),
        status: HealthStatus::Up,
        detail: None,
    }))
}

fn sound(camera_id: CameraId) -> Event {
    Event::new(EventPayload::AudioEvent(AudioEvent {
        camera_id,
        recording_id: None,
        segment_id: None,
        class: AudioClass::GlassBreak,
        confidence: 0.93,
    }))
}

/// Journal `events` through the real writer, as the server does, and
/// return once every one of them is on the feed.
async fn journal(h: &Harness, events: Vec<Event>) {
    let api = h.api.context();
    let mut feed = api.feed.subscribe();
    let cancel = CancellationToken::new();
    let writer = tokio::spawn(run_journal_writer(
        h.infra.bus.subscribe(),
        api.repositories.journal.clone(),
        api.feed.clone(),
        cancel.clone(),
    ));
    let count = events.len();
    for event in events {
        h.infra.bus.publish(event);
    }
    for _ in 0..count {
        feed.recv().await.unwrap();
    }
    cancel.cancel();
    writer.await.unwrap();
}

async fn stream(h: &Harness, last_event_id: Option<&str>, query: &str) -> Vec<TestEvent> {
    h.api.context().shutdown.cancel();
    let mut req = h
        .client
        .get(&format!("/api/events/stream{query}"))
        .bearer(VIEWER);
    if let Some(id) = last_event_id {
        req = req.header("last-event-id", id);
    }
    let res = req.send().await;
    res.assert_status(200);
    res.assert_header("content-type", "text/event-stream");
    res.events()
}

fn ids(events: &[TestEvent]) -> Vec<&str> {
    events.iter().map(|e| e.id.as_deref().unwrap()).collect()
}

#[tokio::test]
async fn reconnecting_with_last_event_id_replays_what_followed_it() {
    let h = Harness::new().await;
    journal(&h, (0..5).map(|i| health(&format!("c{i}"))).collect()).await;

    let events = stream(&h, Some("2"), "").await;
    assert_eq!(ids(&events), ["3", "4", "5"]);
    let components: Vec<String> = events
        .iter()
        .map(|e| e.json::<Value>()["component"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(components, ["c2", "c3", "c4"], "in journal order");
    for event in &events {
        // The SSE event name is the payload's `kind`, so a browser
        // listener and a client parsing the data agree.
        assert_eq!(event.event.as_deref(), Some("system_health"));
        assert_eq!(event.json::<Value>()["kind"], "system_health");
    }
    assert_eq!(events[0].retry, Some(2000), "reconnection advice, once");
    assert_eq!(events[1].retry, None);
    h.client.assert_conformance();
}

/// Resuming from the last id seen leaves nothing to replay; resuming from
/// before the first replays everything.
#[tokio::test]
async fn replay_is_bounded_by_the_journal() {
    let h = Harness::new().await;
    journal(&h, vec![health("a"), health("b")]).await;
    assert!(stream(&h, Some("2"), "").await.is_empty());
    assert_eq!(ids(&stream(&h, Some("0"), "").await), ["1", "2"]);
    h.client.assert_conformance();
}

/// The header is the client's to write: an id the journal never minted is
/// no id at all, and the stream starts at the live tail.
#[tokio::test]
async fn an_unminted_last_event_id_is_no_id() {
    let h = Harness::new().await;
    journal(&h, vec![health("a"), health("b")]).await;
    for id in [None, Some("99"), Some("garbage"), Some("-1")] {
        assert!(stream(&h, id, "").await.is_empty(), "{id:?}");
    }
    h.client.assert_conformance();
}

/// A detection or sound event carries the persisted row's id, which the
/// acknowledge operations accept; the camera filter keeps camera-less
/// events.
#[tokio::test]
async fn events_carry_their_row_identity_and_filter_by_camera() {
    let h = Harness::new().await;
    let (mine, other) = (CameraId::new(), CameraId::new());
    let ours = sound(mine);
    journal(&h, vec![sound(other), ours.clone(), health("storage")]).await;

    let events = stream(&h, Some("0"), &format!("?camera_id={mine}")).await;
    assert_eq!(ids(&events), ["2", "3"]);
    assert_eq!(events[0].event.as_deref(), Some("audio"));
    let data: Value = events[0].json();
    assert_eq!(data["id"], ours.id.to_string());
    assert_eq!(data["camera_id"], mine.to_string());
    assert_eq!(data["label"], "glass_break");
    assert_eq!(events[1].event.as_deref(), Some("system_health"));
    h.client.assert_conformance();
}

/// Evicted footage is about one camera, so the camera filter, and with it
/// the caller's grants, applies to it (adr/0066).
#[tokio::test]
async fn evicted_footage_is_streamed_as_its_cameras() {
    let h = Harness::new().await;
    let (mine, other) = (CameraId::new(), CameraId::new());
    let evicted = |camera_id| {
        Event::new(EventPayload::FootageEvicted(FootageEvictedEvent {
            camera_id,
            limit: EvictionLimit::StoreQuota,
            chunks: 3,
            event_chunks: 1,
            bytes: 300,
            started_at: Timestamp::UNIX_EPOCH,
            ended_at: Timestamp::UNIX_EPOCH,
        }))
    };
    journal(&h, vec![evicted(other), evicted(mine)]).await;

    let events = stream(&h, Some("0"), &format!("?camera_id={mine}")).await;
    assert_eq!(ids(&events), ["2"]);
    assert_eq!(events[0].event.as_deref(), Some("footage_evicted"));
    let data: Value = events[0].json();
    assert_eq!(data["kind"], "footage_evicted");
    assert_eq!(data["limit"], "store_quota");
    assert_eq!(data["chunks"], 3);
    assert_eq!(data["event_chunks"], 1);
    assert_eq!(data["bytes"], 300);
    h.client.assert_conformance();
}

/// A face is announced when it is first seen and again when its label is
/// settled: two events of one sighting, only on its camera's stream.
#[tokio::test]
async fn a_face_is_streamed_as_seen_and_as_settled() {
    let h = Harness::new().await;
    let seen = |camera_id, label| {
        Event::new(EventPayload::FaceSeen(FaceSeenEvent {
            sighting: FaceSightingRow {
                id: FaceSightingId::from_uuid(uuid::Uuid::from_u128(7)),
                camera_id,
                recording_id: None,
                segment_id: None,
                review_item_id: None,
                occurred_at: Timestamp::UNIX_EPOCH,
                label,
                identity_id: None,
                confidence: 0.5,
                bbox: [0.0; 4],
            },
            identity_name: None,
        }))
    };
    let (mine, other) = (CameraId::new(), CameraId::new());
    journal(
        &h,
        vec![
            seen(other, FaceLabel::CantTell),
            seen(mine, FaceLabel::CantTell),
            seen(mine, FaceLabel::Unknown),
        ],
    )
    .await;

    let events = stream(&h, Some("0"), &format!("?camera_id={mine}")).await;
    assert_eq!(ids(&events), ["2", "3"]);
    let data: Vec<Value> = events.iter().map(TestEvent::json).collect();
    assert_eq!(events[0].event.as_deref(), Some("face_seen"));
    assert_eq!(data[0]["label"], "cant_tell");
    assert_eq!(data[1]["label"], "unknown");
    assert_eq!(data[0]["id"], data[1]["id"]);
    h.client.assert_conformance();
}

#[tokio::test]
async fn the_stream_requires_a_token() {
    let h = Harness::new().await;
    h.client
        .get("/api/events/stream")
        .send()
        .await
        .assert_status(401);
    h.client.assert_conformance();
}
