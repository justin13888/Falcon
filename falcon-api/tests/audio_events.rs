//! S68 — the GraphQL audio surface (api/graphql.md): the `audioEvents`
//! query (shared pagination policy, `AudioFilterInput`), the
//! `acknowledgeAudioEvent` mutation, and the `audioEvents` subscription's
//! event-identity contract driven end-to-end through the real
//! `AudioAnalyzer` (row lands first; the envelope carries the row's id).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::sync::Arc;
use std::time::Duration;

use async_graphql::Request;
use falcon_api::{FalconSchema, GraphQLContext, build_schema};
use falcon_core::{CameraId, EventId};
use falcon_db::{AudioEventRow, Repositories};
use falcon_live::HlsRegistry;
use jiff::Timestamp;
use testkit::TestInfra;
use tokio_util::sync::CancellationToken;
use url::Url;

async fn setup() -> (FalconSchema, Repositories, Arc<dyn falcon_core::EventBus>) {
    let infra = TestInfra::new().await.unwrap();
    let gctx = GraphQLContext {
        repositories: infra.repos.clone(),
        event_bus: infra.bus.clone(),
        hls_registry: HlsRegistry::new(),
        public_origin: Url::parse("http://localhost:3000").unwrap(),
        matcher: Arc::new(falcon_vision::CosineFaceMatcher::new(
            Arc::new(infra.repos.clone()),
            0.9,
        )),
        camera_lifecycle: Arc::new(falcon_api::NoopCameraLifecycle),
        ptz: Arc::new(falcon_api::NoPtzBackend),
        discovery: Arc::new(falcon_api::NoDiscovery),
        config_zones: Arc::new(std::collections::HashMap::new()),
    };
    let schema = build_schema()
        .data(gctx)
        .data(falcon_api::User::dev_admin())
        .finish();
    (schema, infra.repos, infra.bus.clone())
}

fn audio_row(camera_id: CameraId, label: &str, at: jiff::Timestamp) -> AudioEventRow {
    AudioEventRow {
        id: EventId::new(),
        camera_id,
        recording_id: None,
        segment_id: None,
        occurred_at: at,
        label: label.into(),
        confidence: 0.9,
        acknowledged_at: None,
    }
}

/// `audioEvents` reads `audio_events` newest-first, honours the shared
/// pagination helpers, and `AudioFilterInput` maps onto the repo filter.
#[tokio::test]
async fn audio_events_query_filters_and_paginates() {
    let (schema, repos, _bus) = setup().await;
    let (cam_a, cam_b) = (CameraId::new(), CameraId::new());
    let base = Timestamp::now();
    for i in 0..3 {
        repos
            .audio
            .insert(&audio_row(
                cam_a,
                "alarm",
                base + jiff::SignedDuration::from_secs(i),
            ))
            .await
            .unwrap();
    }
    repos
        .audio
        .insert(&audio_row(
            cam_b,
            "glass_break",
            base + jiff::SignedDuration::from_secs(10),
        ))
        .await
        .unwrap();

    // Absent filter = match-all; newest first.
    let resp = schema
        .execute(Request::new("{ audioEvents { label occurredAt } }"))
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    let events = data["audioEvents"].as_array().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["label"], "glass_break");

    // Filter by label + camera; limit pages the result.
    let q = format!(
        r#"{{ audioEvents(filter: {{ cameraId: "{cam_a}", label: "alarm" }}, limit: 2) {{ label cameraId }} }}"#
    );
    let resp = schema.execute(Request::new(q)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    let events = data["audioEvents"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|e| e["label"] == "alarm" && e["cameraId"] == cam_a.to_string())
    );
}

/// `acknowledgeAudioEvent` sets `acknowledged_at`; the
/// `onlyUnacknowledged` filter then hides the row.
#[tokio::test]
async fn acknowledge_audio_event_marks_the_row() {
    let (schema, repos, _bus) = setup().await;
    let row = audio_row(CameraId::new(), "sharp_sound", Timestamp::now());
    repos.audio.insert(&row).await.unwrap();

    let mutation = format!(
        r#"mutation {{ acknowledgeAudioEvent(eventId: "{}") }}"#,
        row.id
    );
    let resp = schema.execute(Request::new(mutation)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    assert_eq!(
        resp.data.into_json().unwrap()["acknowledgeAudioEvent"],
        true
    );

    let resp = schema
        .execute(Request::new(
            "{ audioEvents(filter: { onlyUnacknowledged: true }) { id } }",
        ))
        .await;
    let data = resp.data.into_json().unwrap();
    assert!(data["audioEvents"].as_array().unwrap().is_empty());

    // Unknown id → NOT_FOUND-style field error, not silent success.
    let mutation = format!(
        r#"mutation {{ acknowledgeAudioEvent(eventId: "{}") }}"#,
        EventId::new()
    );
    let resp = schema.execute(Request::new(mutation)).await;
    assert!(!resp.errors.is_empty(), "unknown id must error");
}

/// S68 verify (api/graphql.md "Event identity"): the id delivered over the
/// `audioEvents` subscription is the persisted row's id — the analyzer
/// inserts the row, then publishes with `Event::with_identity` — and that
/// id is accepted by `acknowledgeAudioEvent`. Driven through the real
/// `AudioAnalyzer` over the shared bus and repo.
#[tokio::test]
async fn audio_subscription_id_matches_row_and_acknowledges() {
    use falcon_core::WallClock;
    use falcon_db::AudioFilter;
    use falcon_vision::{
        AnalyzerAudioFrame, AudioAnalyzer, AudioAnalyzerConfig, AudioClass, AudioClassifier,
        AudioStreamSpec, G711Law, SoundEvent, StubAudioClassifier,
    };
    use futures::StreamExt as _;

    let (schema, repos, bus) = setup().await;

    // Live subscription over the shared bus; the first poll subscribes.
    let mut sub = schema.execute_stream(Request::new(
        "subscription { audioEvents { id occurredAt label confidence } }",
    ));

    let camera_id = CameraId::new();
    let classifier: Arc<dyn AudioClassifier> =
        Arc::new(StubAudioClassifier::new(vec![SoundEvent {
            class: AudioClass::GlassBreak,
            confidence: 0.93,
            offset: Duration::ZERO,
        }]));
    let analyzer = AudioAnalyzer::new(
        AudioAnalyzerConfig {
            event_debounce: Duration::ZERO,
            ..AudioAnalyzerConfig::default()
        },
        classifier,
        Arc::new(repos.clone()),
        bus,
        WallClock::shared(),
    );

    // Drive one full analysis buffer once the subscription is live: 6 s of
    // 8 kHz G.711 resamples to >4.8 s at 16 kHz, completing one buffer.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let frames = futures::stream::iter(vec![AnalyzerAudioFrame {
            camera_id,
            payload: bytes::Bytes::from(vec![0x80u8; 48_000]),
            spec: AudioStreamSpec::G711 { law: G711Law::Ulaw },
        }]);
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();
    });

    let resp = tokio::time::timeout(Duration::from_secs(3), sub.next())
        .await
        .expect("subscription timed out")
        .expect("subscription ended without an event");
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().unwrap();
    let event = &data["audioEvents"];
    assert_eq!(event["label"], "glass_break");
    let sub_id = event["id"].as_str().unwrap().to_string();

    let rows = repos
        .audio
        .list(&AudioFilter::default(), 10, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "the analyzer persists exactly one row");
    assert_eq!(
        sub_id,
        rows[0].id.to_string(),
        "subscription event id must equal the persisted row id"
    );

    let mutation = format!(r#"mutation {{ acknowledgeAudioEvent(eventId: "{sub_id}") }}"#);
    let resp = schema.execute(Request::new(mutation)).await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let rows = repos
        .audio
        .list(&AudioFilter::default(), 10, 0)
        .await
        .unwrap();
    assert!(rows[0].acknowledged_at.is_some());
}
