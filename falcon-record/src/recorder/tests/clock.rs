//! The clock steps under a running recorder.

use futures::StreamExt as _;

use super::*;

/// Record 400 ms of media in chunks of 100 ms, with the wall clock moved by
/// `step_ms` halfway. Returns each chunk with its segments.
async fn recorded_over(step_ms: i64) -> Vec<(falcon_db::Chunk, Vec<Segment>)> {
    let camera_id = CameraId::new();
    let (pool, media) = setup(camera_id).await;
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let chunks = chunk_repo(&pool);
    let recorder = Recorder::new(
        RecorderConfig {
            target_segment_duration: Duration::from_millis(20),
            max_segment_duration: Duration::from_millis(100),
            chunk_duration: Duration::from_millis(100),
            ..RecorderConfig::defaults_for_camera(camera_id)
        },
        media,
        Arc::new(ConcatSegmentMuxer),
        Arc::new(AlwaysRecord),
        segments.clone(),
        chunks.clone(),
        Arc::new(SqlxRecordingRepo::new(pool)),
        Arc::new(BroadcastEventBus::new(64)),
    );
    let ingest = SyntheticCameraIngest::new(camera_id)
        .with_frame_interval(Duration::from_millis(2))
        .with_keyframe_every(10)
        .with_total_frames(200);
    let (params, stream) = ingest.start().await.unwrap();
    let noon = Timestamp::from_second(1_800_000_000).unwrap();
    // Not where a chunk ends, so the step falls inside one.
    let stepped_at = Duration::from_millis(250);
    let stream = stream.map(move |frame| {
        frame.map(|mut frame| {
            let step = if frame.pts < stepped_at { 0 } else { step_ms };
            frame.received_at = noon + frame.pts + jiff::SignedDuration::from_millis(step);
            frame
        })
    });
    let recording = recorder
        .run(params, Box::pin(stream), CancellationToken::new())
        .await
        .unwrap();

    let mut held: Vec<(falcon_db::Chunk, Vec<Segment>)> = Vec::new();
    for segment in segments
        .list_for_recording(recording, u32::MAX, 0)
        .await
        .unwrap()
    {
        match held.last_mut() {
            Some((chunk, of)) if chunk.storage_key == segment.storage_key => of.push(segment),
            _ => {
                let chunk = chunks.get(&segment.storage_key).await.unwrap().unwrap();
                held.push((chunk, vec![segment]));
            }
        }
    }
    held
}

/// Holds, tiers and retention find footage by when its chunk began and
/// ended. A chunk whose last fragment came after the clock was set back
/// ended before it began, so nothing found it, and a hold did not keep it.
#[tokio::test]
async fn a_chunk_spans_its_footage_whatever_the_clock_does() {
    for step_ms in [-3_600_000, -30, 0, 30, 3_600_000] {
        let held = recorded_over(step_ms).await;
        let mut recorded = 0.0;
        for (chunk, segments) in &held {
            assert_eq!(chunk.state, ChunkState::Sealed);
            for segment in segments {
                recorded += segment.duration_seconds;
                let end = segment.started_at + Duration::from_secs_f64(segment.duration_seconds);
                assert!(
                    chunk.started_at <= segment.started_at && end <= chunk.ended_at,
                    "step of {step_ms} ms: {}..{} is not in {}..{}",
                    segment.started_at,
                    end,
                    chunk.started_at,
                    chunk.ended_at
                );
            }
            // Nor does it claim the hour the clock skipped.
            let span = chunk.ended_at.duration_since(chunk.started_at);
            assert!(
                span <= jiff::SignedDuration::from_millis(200),
                "step of {step_ms} ms: a chunk of {span:#}"
            );
        }
        assert!(
            recorded >= 0.38,
            "step of {step_ms} ms: only {recorded} s of 0.4 s is stored"
        );
    }
}
