//! Classifying a full buffer, and reporting what was heard.

use std::sync::Arc;
use std::time::{Duration, Instant};

use falcon_core::{AudioEvent, AudioEventRow, CameraId, Event, EventId, EventPayload};
use metrics::{counter, histogram};
use tracing::{instrument, warn};

use super::AudioAnalyzer;
use super::classifier::{AudioClassifier, SoundEvent};
use crate::deferred::DeferredWrite;
use crate::error::CvError;
use crate::pcm::ANALYSIS_SAMPLE_RATE;

impl AudioAnalyzer {
    /// Record a finished classification and emit its events. Failures are
    /// logged and counted, never propagated (cv/audio.md D3).
    #[instrument(skip(self, done), fields(camera_id = %done.camera_id))]
    pub(super) async fn finish_classification(&self, done: Classified) {
        histogram!("falcon_cv_audio_classify_seconds",
            "classifier" => self.classifier.name())
        .record(done.elapsed.as_secs_f64());
        let outcome = match done.result {
            Ok(events) => self.emit_events(done.camera_id, done.samples, events).await,
            Err(e) => Err(e),
        };
        if let Err(e) = outcome {
            warn!(camera_id = %done.camera_id, error = %e,
                "audio buffer classification failed");
        }
    }

    /// Steps 3–7 of the per-camera flow (cv/audio.md): threshold, debounce,
    /// persist-then-publish, then the optional gate trigger.
    async fn emit_events(
        &self,
        camera_id: CameraId,
        buffer_samples: usize,
        events: Vec<SoundEvent>,
    ) -> Result<(), CvError> {
        for event in events {
            if event.confidence < self.config.confidence_threshold {
                continue;
            }
            let key = (camera_id, event.class);
            let now = Instant::now();
            let should_emit = {
                let guard = self.last_emit.lock();
                !matches!(
                    guard.get(&key).copied(),
                    Some(last) if now.duration_since(last) < self.config.event_debounce
                )
            };
            if !should_emit {
                continue;
            }
            // `occurred_at` is the classified window's start (cv/audio.md
            // "Persistence and events"): the buffer ends ~now, so the window
            // start is `now - (buffer span - offset)`.
            let buffer_span =
                Duration::from_secs_f64(buffer_samples as f64 / f64::from(ANALYSIS_SAMPLE_RATE));
            let occurred_at = self.clock.now()
                - jiff::SignedDuration::try_from(buffer_span.saturating_sub(event.offset))
                    .unwrap_or(jiff::SignedDuration::ZERO);
            // One read shared by the row and the envelope, so a segment cut
            // between them cannot make a subscriber and the database
            // disagree about the same event id's footage.
            let (recording_id, segment_id) = self.footage_for(camera_id);
            let row = AudioEventRow {
                id: EventId::new(),
                camera_id,
                recording_id,
                segment_id,
                occurred_at,
                label: event.class.as_str().to_string(),
                confidence: event.confidence,
                acknowledged_at: None,
            };
            // Persist BEFORE publish (steps 5-6; pipeline.md D2): the row is
            // the durable record, the bus is lossy fan-out. A failed insert
            // defers the row (the event still publishes — alert timeliness
            // beats row/event consistency); with no queue, nothing was
            // persisted or published, so the debounce is NOT armed.
            if let Err(e) = self.sink.insert_sound_event(&row).await {
                match &self.deferred {
                    Some(queue) => {
                        warn!(error = %e, row_id = %row.id,
                            "audio event insert failed; deferring row for retry");
                        queue.enqueue(DeferredWrite::Audio(row.clone()));
                    }
                    None => return Err(e.into()),
                }
            }
            self.last_emit.lock().insert(key, now);
            // Publish with the persisted row's identity (Event::with_identity)
            // so a subscriber's Event.id is the id `acknowledgeAudioEvent`
            // accepts (api/graphql.md "Event identity").
            self.event_bus.publish(Event::with_identity(
                row.id,
                row.occurred_at,
                EventPayload::AudioEvent(AudioEvent {
                    camera_id,
                    recording_id,
                    segment_id,
                    class: event.class,
                    confidence: event.confidence,
                }),
            ));
            counter!("falcon_cv_audio_events_total",
                "class" => event.class.as_str())
            .increment(1);
            // Step 7: the one-way, fire-and-forget gate trigger — after the
            // durable effects, and never able to fail them (cv/audio.md D3).
            if let Some(trigger) = &self.trigger
                && self.config.trigger_classes.contains(&event.class)
            {
                // Armed from the emitting instant on the analyzer's clock —
                // the wall clock that stamps frame `received_at` at ingest —
                // so a recorder deciding frames late still keys the window
                // on when those frames arrived.
                trigger.force_open(camera_id, self.clock.now(), self.config.trigger_cooldown);
                counter!("falcon_cv_audio_triggers_total",
                    "camera" => camera_id.to_string())
                .increment(1);
            }
        }
        Ok(())
    }
}

/// Most analysis buffers classifying at once across every camera. Each
/// camera completes a buffer every 4.8 s, so this only binds when the
/// classifier has fallen far behind.
pub(super) const MAX_BUFFERS_IN_FLIGHT: usize = 64;

/// One analysis buffer's classification, ready to emit.
pub(super) struct Classified {
    camera_id: CameraId,
    samples: usize,
    elapsed: Duration,
    result: Result<Vec<SoundEvent>, CvError>,
}

/// Classify one buffer. Owns everything it touches, so the analyzer can
/// hold many of these in flight at once.
pub(super) async fn classify_buffer(
    classifier: Arc<dyn AudioClassifier>,
    camera_id: CameraId,
    buffer: Vec<f32>,
) -> Classified {
    let started = Instant::now();
    let result = classifier.classify(camera_id, &buffer).await;
    Classified {
        camera_id,
        samples: buffer.len(),
        elapsed: started.elapsed(),
        result,
    }
}
